# SPDX-FileCopyrightText: 2026 kent8192
# SPDX-License-Identifier: BUSL-1.1
# See enterprise/LICENSE.

"""Kubernetes boundary: private credentials, secret transport and preview disk handoff."""

import base64
import json
import hashlib
import os
from pathlib import Path
import stat
import subprocess
import sys
import tomllib
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch

import yaml

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "control"))
sys.path.insert(0, str(Path(__file__).resolve().parent))
import kube
from kubefake import PROJECT, WORKLOAD_ROOT, FakeCluster
from policy import IMAGE_KINDS, Refused

HANDLE = f"projects/{PROJECT}/zones/us-central1-a/disks/aidash-preview-tls"
OUTPUT = {
    "workload_root": WORKLOAD_ROOT,
    "egress_service_account": "egress@example.test",
    "hostname": "pr-2.aidash.run",
    "runtime_secret": "pr-2",
    "provider_credentials": None,
}
RUNTIME = {"AIDASH_OIDC_CLIENT_ID": "client", "AIDASH_OIDC_CLIENT_SECRET": "client-secret"}
RANDOM_HOST = "0123456789abcdef" * 2 + ".preview.aidash.run"
# PostgreSQL role passwords are 64 hex digits.
PASSWORDS = {"owner": "1" * 64, "server": "2" * 64, "memory-recovery": "3" * 64}


class ClusterCommandTests(unittest.TestCase):
    def test_credentials_are_private_and_secret_material_never_reaches_argv_or_values(self):
        commands = []
        files = {}

        def run(*args, data=None, timeout=900, env=None):
            commands.append((args, data, env))
            if args[0] == "helm" and "upgrade" in args:
                path = Path(args[args.index("--values") + 1])
                self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o600)
                files["values"] = path.read_text()
            if args[:2] == ("kubectl", "--kubeconfig") and "get" in args and "secret" in args:
                return json.dumps({"metadata": {"resourceVersion": "1"}, "data": {
                    name: base64.b64encode(PASSWORDS.get(name, f"{name}-token").encode()).decode()
                    for name in kube.IDENTITY_TOKENS
                }}).encode()
            return b""

        with TemporaryDirectory() as directory, patch.object(kube, "run", run):
            cluster = kube.connect(
                {"project_id": PROJECT},
                {"name": "aidash", "location": "us-central1-a", "project_id": PROJECT, "pod_cidr": "10.44.0.0/14"},
                directory,
            )
            credentials = commands[0]
            self.assertEqual(credentials[0][:5], ("gcloud", "container", "clusters", "get-credentials", "aidash"))
            self.assertIn("--dns-endpoint", credentials[0])
            self.assertEqual(credentials[2], {"KUBECONFIG": str(Path(directory) / "kubeconfig")})
            self.assertEqual(stat.S_IMODE((Path(directory) / "kubeconfig").stat().st_mode), 0o600)
            settings = kube.materialize(cluster, "pr-2", PROJECT, OUTPUT, dict(RUNTIME, AIDASH_SECRET_OPENAI="sk-private"))
            cluster.upgrade("aidash-pr-2", "app", kube.APP_CHART, {"gcip": {"settings": settings["gcip"]}})
            kube.database_roles(cluster, "pr-2")
            kube.observer_role(cluster, "pr-2")
            kube.memory_role(cluster, "pr-2")
            self.assertEqual(os.listdir(directory), ["kubeconfig"])
        stdin = b"".join(data or b"" for _, data, _ in commands)
        argv = json.dumps([[str(arg) for arg in args] for args, _, _ in commands])
        for value in ("sk-private", "client-secret", "database-token", "runner-token", *PASSWORDS.values()):
            self.assertNotIn(value, argv)
            self.assertNotIn(value, files["values"])
        self.assertIn(base64.b64encode(b"sk-private"), stdin)
        self.assertTrue(all(args[1:3] == ("--kubeconfig", Path(directory) / "kubeconfig") for args, _, _ in commands[1:]))
        applied = [json.loads(data) for args, data, _ in commands if "apply" in args]
        self.assertTrue(all("--server-side" in args for args, _, _ in commands if "apply" in args))
        self.assertEqual(
            {item["metadata"]["name"] for item in applied},
            {"app-runtime", "app-workload-trust"},
        )
        # Role passwords reach PostgreSQL only through exec stdin: the legacy
        # ownership check, the roles, PGroonga, then the observer.
        execs = [(args, data) for args, data, _ in commands if "exec" in args]
        self.assertEqual(len(execs), 5)
        self.assertTrue(all("-i" in args for args, _ in execs))
        for password in PASSWORDS.values():
            self.assertNotIn(password.encode(), stdin)


class RuntimeConfigurationTests(unittest.TestCase):
    def setUp(self):
        self.cluster = FakeCluster([])
        self.cluster.put({"kind": "Namespace", "metadata": {"name": "aidash-pr-2"}})

    def materialize(self, runtime, output=OUTPUT):
        return kube.materialize(self.cluster, "pr-2", PROJECT, output, runtime)

    def test_deployment_bootstrap_settings_are_public_cloud_only_and_immutable(self):
        descriptor = {"offering": "cloud", "key": {"kms":
            "projects/fixture/locations/us-central1/keyRings/federation/cryptoKeys/deployment/cryptoKeyVersions/1"}}
        settings = self.materialize(dict(RUNTIME, deployment=descriptor))
        self.assertEqual(settings["deployment"], descriptor)
        self.assertNotIn("deployment", self.cluster.secret("aidash-pr-2", "app-runtime"))
        self.assertEqual(self.materialize(RUNTIME)["deployment"], {"offering": "cloud"})
        for invalid in ({"offering": "dedicated"}, {"offering": "self-hosted"},
                        {"offering": "cloud", "extra": True}, {"key": descriptor["key"]},
                        {"offering": "cloud", "key": {"kms": "projects/p/cryptoKeyVersions/latest"}},
                        {"offering": "cloud", "key": dict(descriptor["key"], file="/key")},
                        None, [], "cloud"):
            before = list(self.cluster.calls)
            with self.subTest(invalid=invalid), self.assertRaises(Refused):
                self.materialize(dict(RUNTIME, deployment=invalid))
            self.assertEqual(self.cluster.calls, before)
        self.cluster.put({"kind": "ConfigMap", "metadata": {
            "name": "app-aidash-deployment-settings", "namespace": "aidash-pr-2"},
            "data": {"settings.json": json.dumps({"deployment": descriptor})}})
        self.assertEqual(self.materialize(dict(RUNTIME, deployment=descriptor))["deployment"], descriptor)
        for changed in ({"offering": "cloud"}, dict(descriptor, key={"kms": descriptor["key"]["kms"][:-1] + "2"})):
            with self.subTest(changed=changed), self.assertRaisesRegex(Refused, "rollover"):
                self.materialize(dict(RUNTIME, deployment=changed))

    def test_common_auth_materializes_only_cloud_credentials_and_private_tls_files(self):
        runtime = {
            "AIDASH_OIDC_CLIENT_ID": "cloud", "AIDASH_OIDC_CLIENT_SECRET": "c" * 40,
            "dashboard": {
                "oidc": {"issuer": "https://auth.example.test", "public_origin": "https://pr-2.aidash.run"},
                "common_auth": {
                    "grpc_endpoint": "https://authentication.internal:9091", "server_domain": "authentication.internal",
                    "source_issuers": {"https://securetoken.google.com/project/tenants/shared": ""},
                },
            },
            "common_auth_tls": {"ca.pem": "-----BEGIN CERTIFICATE-----\nfixture-ca\n-----END CERTIFICATE-----",
                                "cloud.pem": "-----BEGIN CERTIFICATE-----\nfixture-client\n-----END CERTIFICATE-----",
                                "cloud-key.pem": "-----BEGIN PRIVATE KEY-----\nfixture-key\n-----END PRIVATE KEY-----"},
        }
        settings = self.materialize(runtime)
        self.assertIsNone(settings["gcip"])
        self.assertEqual(settings["common_auth"], "app-common-auth")
        stored = self.cluster.secret("aidash-pr-2", "app-runtime")
        self.assertEqual(stored["AIDASH_OIDC_ISSUER"], "https://auth.example.test")
        self.assertNotIn("common_auth_tls", stored)
        files = self.cluster.secret("aidash-pr-2", "app-common-auth")
        self.assertEqual({key: files[key] for key in runtime["common_auth_tls"]}, runtime["common_auth_tls"])
        dashboard = tomllib.loads(files["settings.toml"])["dashboard"]
        self.assertEqual(dashboard["oidc"]["client_secret"], "${AIDASH_OIDC_CLIENT_SECRET}")
        self.assertEqual(dashboard["oidc"]["session_idle_seconds"], 604800)
        self.assertEqual(dashboard["oidc"]["session_absolute_seconds"], 2592000)
        for value, accepted in (("2592000", True), ("2592001", False)):
            with self.subTest(value=value):
                override = dict(runtime, AIDASH_OIDC_SESSION_ABSOLUTE_SECONDS=value)
                if accepted:
                    self.materialize(override)
                else:
                    with self.assertRaises(Refused):
                        self.materialize(override)
        self.assertEqual(dashboard["common_auth"]["source_issuers"], runtime["dashboard"]["common_auth"]["source_issuers"])
        self.assertEqual(dashboard["common_auth"]["client_private_key_file"], "/run/auth-tls/cloud-key.pem")
        release = {"images": {kind: f"registry.example/{kind}@sha256:" + "a" * 64 for kind in IMAGE_KINDS}}
        output = dict(OUTPUT, server_service_account="server@example.test", worker_service_account="worker@example.test")
        values = kube.app_values(self.cluster, "test", output, release, "a" * 40, settings)
        self.assertEqual(values["commonAuth"], {"existingSecret": "app-common-auth"})
        for secret in (*runtime["common_auth_tls"].values(), runtime["AIDASH_OIDC_CLIENT_SECRET"]):
            self.assertNotIn(secret, json.dumps(values))
        for update in ({"dashboard": dict(runtime["dashboard"], gcip={})}, {"common_auth_tls": {}},
                       {"AIDASH_OIDC_CLIENT_ID": "marketplace"},
                       {"dashboard": dict(runtime["dashboard"], oidc={"issuer": "http://auth.internal", "public_origin": "https://pr-2.aidash.run"})}):
            with self.subTest(update=list(update)), self.assertRaises(Refused):
                self.materialize(dict(runtime, **update))

    def test_demo_data_is_enabled_for_nonproduction_servers_and_job_only(self):
        # The server Deployment reads app-runtime through envFrom; the copied
        # migration Job inherits the same envFrom. Both need the setting so a
        # sign-in can fulfil the Reservations that the Job loaded.
        self.materialize(RUNTIME)
        self.assertEqual(
            self.cluster.secret("aidash-pr-2", "app-runtime")["AIDASH_DEMO_DATA_ENABLED"],
            "true",
        )
        production = FakeCluster([])
        production.put({"kind": "Namespace", "metadata": {"name": "aidash-production"}})
        output = dict(OUTPUT, hostname="aidash.run", runtime_secret="production")
        kube.materialize(production, "production", PROJECT, output, RUNTIME)
        self.assertNotIn(
            "AIDASH_DEMO_DATA_ENABLED",
            production.secret("aidash-production", "app-runtime"),
        )

    def test_observer_never_receives_the_application_database_login(self):
        self.materialize(RUNTIME)
        tokens = self.cluster.secret("aidash-pr-2", "aidash-identity")
        self.assertEqual(set(tokens), {"framework"})
        for name in ("app-runner", "app-memory-recovery", "env-activity", "app-migration", "env-postgres"):
            self.assertIsNone(self.cluster.get("secret", name, "aidash-pr-2"))
        self.assertNotIn("DATABASE_URL", self.cluster.secret("aidash-pr-2", "app-runtime"))

    def test_random_origin_refuses_legacy_oidc_and_dynamic_auth_helper(self):
        output = dict(OUTPUT, hostname=RANDOM_HOST)
        gcip = {
            "project_id": PROJECT, "web_api_key": "public", "public_origin": "https://" + RANDOM_HOST,
            "tenant_bindings": {"pool": "acme"},
        }
        for runtime in [RUNTIME, {"dashboard": {"gcip": dict(gcip, auth_helper="public_origin")}}]:
            with self.subTest(runtime=runtime), self.assertRaises(Refused):
                self.materialize(runtime, output)
        settings = self.materialize({"dashboard": {"gcip": gcip}}, output)
        release = {"images": {kind: f"registry.example/{kind}@sha256:" + "a" * 64 for kind in IMAGE_KINDS}}
        edge = kube.env_values("pr-2", output, release, settings)["edge"]
        self.assertEqual(edge["tlsSecret"], "aidash-preview-tls")
        self.assertEqual(edge["existingTlsClaim"], "")
        self.assertEqual(edge["firebaseProject"], "")

    def test_unsupported_or_conflicting_runtime_configuration_is_refused(self):
        gcip = {"project_id": PROJECT, "web_api_key": "public", "public_origin": "https://pr-2.aidash.run", "tenant_bindings": {}}
        for runtime in [
            dict(RUNTIME, DATABASE_URL="postgres://elsewhere"),
            dict(RUNTIME, REINHARDT_SECRET_KEY="forged"),
            {"AIDASH_OIDC_CLIENT_ID": "client"},
            dict(RUNTIME, dashboard={"gcip": gcip}),
            {"dashboard": {"gcip": dict(gcip, public_origin="https://other.aidash.run")}},
            {"dashboard": {"gcip": dict(gcip, unexpected=True)}},
            {"dashboard": {"gcip": dict(gcip, auth_helper="auth.example.test")}},
            {"dashboard": {"gcip": dict(gcip, sign_in_domains=["acme.example"])}},
            dict(RUNTIME, AIDASH_SECRET_MULTILINE="a\nb"),
        ]:
            with self.subTest(runtime=runtime), self.assertRaises(Refused):
                self.materialize(runtime)
        self.assertNotIn(("secret", "aidash-pr-2", "app-runtime"), self.cluster.objects)

    def test_byok_descriptor_requires_a_stable_fingerprint_and_matching_broker(self):
        store = {"kind": "secret_manager", "byok_project_id": "aidash-byok-fixture", "environment_id": "pr-2"}
        broker = {"endpoint": "https://broker", "issuer": "https://issuer", "audience": "pr-2", "kid": "1"}
        tenant = {"endpoint": "https://tenant-broker", "issuer": "aidash-server", "audience": "pr-2-tsec", "kid": "2"}
        descriptor = {"fingerprint_key": {"env": "AIDASH_PROVIDER_FINGERPRINT_KEY"}, "store": store,
                      "broker": broker, "tenant_secret_broker": tenant}
        output = dict(OUTPUT, provider_credentials=descriptor)
        with self.assertRaisesRegex(Refused, "fingerprint"):
            self.materialize(dict(RUNTIME, AIDASH_PROVIDER_FINGERPRINT_KEY="short"), output)
        with self.assertRaisesRegex(Refused, "broker"):
            self.materialize(dict(RUNTIME, AIDASH_PROVIDER_FINGERPRINT_KEY="f" * 32), dict(output, provider_credentials=dict(descriptor, broker=dict(broker, audience="test"))))
        with self.assertRaisesRegex(Refused, "Tenant Secret broker"):
            self.materialize(dict(RUNTIME, AIDASH_PROVIDER_FINGERPRINT_KEY="f" * 32), dict(output, provider_credentials=dict(descriptor, tenant_secret_broker=dict(tenant, audience="pr-2"))))
        settings = self.materialize(dict(RUNTIME, AIDASH_PROVIDER_FINGERPRINT_KEY="f" * 32), output)
        self.assertEqual(settings["provider"], descriptor)
        expected = {"fingerprint_key": None, "store": None, "broker": None, "tenant_secret_broker": None}
        self.assertEqual(self.materialize(RUNTIME)["provider"], expected)
        # Terraform state written before #310 gains the explicit none.
        legacy = {key: value for key, value in descriptor.items() if key != "tenant_secret_broker"}
        legacy_output = dict(OUTPUT, provider_credentials=legacy)
        self.assertEqual(self.materialize(dict(RUNTIME, AIDASH_PROVIDER_FINGERPRINT_KEY="f" * 32), legacy_output)["provider"], legacy | {"tenant_secret_broker": None})


class PreviewTlsTests(unittest.TestCase):
    def setUp(self):
        self.calls = []
        self.cluster = FakeCluster(self.calls)
        self.context = patch.object(kube.time, "sleep")
        self.sleep = self.context.start()
        self.addCleanup(self.context.stop)
        kube.bind_preview_tls(self.cluster, "pr-1", HANDLE)
        self.cluster.workload("deployment", "aidash-pr-1", "env-environment-edge", 0)

    def test_running_edge_or_lingering_attachment_never_releases_the_disk(self):
        for running in [True, False]:
            with self.subTest(running=running):
                self.cluster.workload("deployment", "aidash-pr-1", "env-environment-edge", int(running))
                self.cluster.attached["aidash-preview-tls"] = 0 if running else 10 ** 6
                self.calls.clear()
                with patch.object(kube.time, "monotonic", side_effect=[0, 0, 1000, 1000]):
                    with self.assertRaisesRegex(RuntimeError, "still in use by aidash-pr-1"):
                        kube.bind_preview_tls(self.cluster, "pr-2", HANDLE)
                self.assertFalse(kube.preview_tls_available(self.cluster, "pr-2"))
                self.assertEqual(self.calls, [])
                self.assertEqual(self.cluster.get("persistentvolume", "aidash-preview-tls")["spec"]["claimRef"]["namespace"], "aidash-pr-1")

    def test_preview_volume_must_reference_the_managed_disk(self):
        with self.assertRaises(Refused):
            kube.bind_preview_tls(self.cluster, "pr-2", HANDLE.replace("aidash-preview-tls", "other"))


class WildcardTlsTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.files = TemporaryDirectory()
        cls.directory = Path(cls.files.name)
        for name, host in [("preview", "*.preview.aidash.run"), ("other", "*.aidash.run")]:
            subprocess.run([
                "openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes", "-days", "2",
                "-subj", "/CN=" + host, "-addext", "subjectAltName=DNS:" + host,
                "-out", str(cls.directory / (name + ".crt")), "-keyout", str(cls.directory / (name + ".key")),
            ], check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        subprocess.run([
            "openssl", "x509", "-in", str(cls.directory / "preview.crt"),
            "-signkey", str(cls.directory / "preview.key"), "-days", "0",
            "-out", str(cls.directory / "expired.crt"),
        ], check=True, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)

    @classmethod
    def tearDownClass(cls):
        cls.files.cleanup()

    def test_only_valid_matching_wildcard_material_reaches_the_edge_secret(self):
        cluster = FakeCluster([])
        certificate = (self.directory / "preview.crt").read_text()
        key = (self.directory / "preview.key").read_text()
        kube.install_preview_tls(cluster, "pr-2", certificate, key)
        tls = cluster.get("secret", "aidash-preview-tls", "aidash-pr-2")
        self.assertEqual(tls["type"], "kubernetes.io/tls")
        self.assertEqual(cluster.secret("aidash-pr-2", "aidash-preview-tls"), {"tls.crt": certificate, "tls.key": key})
        for cert, private, identity in [
            ((self.directory / "other.crt").read_text(), (self.directory / "other.key").read_text(), "pr-2"),
            (certificate, (self.directory / "other.key").read_text(), "pr-2"),
            (certificate, key, "test"),
            ("not a certificate", key, "develop"),
            ((self.directory / "expired.crt").read_text(), key, "develop"),
        ]:
            with self.subTest(identity=identity, certificate=cert[:20]), self.assertRaises(Refused):
                kube.install_preview_tls(cluster, identity, cert, private)
        self.assertEqual(cluster.secret("aidash-pr-2", "aidash-preview-tls")["tls.key"], key)

    def test_environment_without_live_pods_is_already_sealed(self):
        # A stop whose node pool apply failed leaves every workload at zero; there is
        # no edge to exec into and no producer, so sealing never restores writers.
        self.workloads(edge=0, writers=0, dependencies=0)
        self.assertTrue(kube.seal(self.cluster, "test"))
        self.assertTrue(kube.seal(self.cluster, "pr-9"))
        self.assertEqual(self.calls, [])
        self.assertEqual(self.cluster.replicas("aidash-test", "deployment", "app-aidash-server"), 0)


class SealAndMigrationTests(unittest.TestCase):
    def setUp(self):
        self.calls = []
        self.cluster = FakeCluster(self.calls)
        for context in (patch.object(kube.time, "sleep"), patch.object(kube.time, "time", return_value=10000)):
            context.start()
            self.addCleanup(context.stop)
        self.cluster.put({"kind": "Namespace", "metadata": {"name": "aidash-test"}})
        self.cluster.put({"kind": "Namespace", "metadata": {"name": "aidash-test-sandbox"}})
        self.cluster.put({"kind": "CronJob", "metadata": {"name": "env-environment-activity", "namespace": "aidash-test"}, "spec": {}})
        self.cluster.put({"kind": "ConfigMap", "metadata": {"name": "env-environment-activity", "namespace": "aidash-test"}})

    def workloads(self, edge, writers, dependencies=1):
        for name, replicas in (
            ("app-aidash-server", writers), ("app-aidash-worker", writers),
            ("app-execution-runner", dependencies), ("env-environment-edge", edge),
        ):
            self.cluster.workload("deployment", "aidash-test", name, replicas)
        for name in ("env-environment-postgres", "env-environment-nats"):
            self.cluster.workload("statefulset", "aidash-test", name, dependencies)

    def test_failed_deployment_without_started_producers_is_sealed_by_draining(self):
        # After a failed migration the writers crash at startup and the Runner is at
        # zero. The collector cannot observe the Runner, so requiring a fresh idle
        # observation would roll back into writers that never become ready.
        self.workloads(edge=1, writers=1, dependencies=1)
        self.cluster.workload("deployment", "aidash-test", "app-execution-runner", 0)
        self.cluster.crashing |= {"app-aidash-server", "app-aidash-worker"}
        self.cluster.dynamic_claim("aidash-test", kube.JOURNAL_CLAIM)
        self.cluster.script = ["error"]
        self.assertTrue(kube.seal(self.cluster, "test"))
        self.assertEqual(self.calls, [
            ("admission", "test", "close"), ("scale", "test", "server", 0), ("scale", "test", "worker", 0),
        ])
        self.assertEqual(self.cluster.replicas("aidash-test", "deployment", "app-aidash-server"), 0)
        self.assertIsNotNone(self.cluster.get("persistentvolumeclaim", kube.JOURNAL_CLAIM, "aidash-test"))

    def test_leftover_issuer_pod_cannot_block_a_seal_or_count_as_a_writer(self):
        issuer = {"metadata": {"labels": {"app.kubernetes.io/component": "bootstrap-issuer"}},
                  "status": {"phase": "Running", "containerStatuses": [{"state": {"running": {}}}]}}
        def items(kind, namespace, selector=None):
            return [issuer] if kind == "pods" and selector is None else []
        with patch.object(self.cluster, "items", items):
            self.assertFalse(kube.running_producers(self.cluster, "aidash-test"))
            self.assertTrue(kube.seal(self.cluster, "test"))
        self.assertEqual(self.calls, [])

    def test_a_started_runner_still_requires_an_idle_observation(self):
        # Crashing writers alone do not prove the Environment idle: the Runner may hold a Run.
        self.workloads(edge=1, writers=1, dependencies=1)
        self.cluster.crashing |= {"app-aidash-server", "app-aidash-worker"}
        self.cluster.script = ["error"]
        self.assertFalse(kube.seal(self.cluster, "test"))
        self.assertIn(("observe", "test"), self.calls)
        self.assertEqual(self.cluster.replicas("aidash-test", "deployment", "app-aidash-server"), 1)

    def test_missing_sandbox_namespace_cannot_skip_observation(self):
        self.workloads(edge=1, writers=1, dependencies=1)
        self.cluster.workload("deployment", "aidash-test", "app-execution-runner", 0)
        self.cluster.crashing |= {"app-aidash-server", "app-aidash-worker"}
        del self.cluster.objects[self.cluster.key("namespace", "aidash-test-sandbox")]
        self.cluster.script = ["error"]
        self.assertFalse(kube.seal(self.cluster, "test"))

    def test_unavailable_runner_with_sandbox_pod_cannot_skip_observation(self):
        self.workloads(edge=1, writers=1, dependencies=1)
        self.cluster.workload("deployment", "aidash-test", "app-execution-runner", 0)
        self.cluster.crashing |= {"app-aidash-server", "app-aidash-worker"}
        self.cluster.workload("deployment", "aidash-test-sandbox", "surviving-execution", 1)
        self.cluster.script = ["error"]
        self.assertFalse(kube.seal(self.cluster, "test"))
        self.assertIn(("observe", "test"), self.calls)

    def test_crash_looping_runner_cannot_skip_observation(self):
        self.workloads(edge=1, writers=1, dependencies=1)
        self.cluster.crashing |= {"app-aidash-server", "app-aidash-worker", "app-execution-runner"}
        self.cluster.script = ["error"]
        self.assertFalse(kube.seal(self.cluster, "test"))
        self.assertIn(("observe", "test"), self.calls)

    def test_migration_pod_satisfies_the_copied_co_location_term(self):
        # As rendered by the app chart when server and worker share the RWO claims.
        term = {"topologyKey": "kubernetes.io/hostname", "labelSelector": {"matchLabels": {
            "app.kubernetes.io/instance": "app", "aidash.run/co-located": "true",
        }}}
        for colocated in (True, False):
            with self.subTest(colocated=colocated):
                labels = {"app.kubernetes.io/instance": "app", "app.kubernetes.io/component": "server"}
                affinity = {}
                if colocated:
                    labels["aidash.run/co-located"] = "true"
                    affinity = {"podAffinity": {"requiredDuringSchedulingIgnoredDuringExecution": [term]}}
                self.cluster.put({
                    "kind": "Deployment", "metadata": {"name": "app-aidash-server", "namespace": "aidash-test"},
                    "spec": {"replicas": 0, "template": {"metadata": {"labels": labels}, "spec": {
                        "affinity": affinity, "containers": [{"name": "aidash", "args": ["server"]}],
                    }}},
                })
                kube.migrate(self.cluster, "test", "a" * 40)
                (key,) = [key for key in self.cluster.objects if key[0] == "job"]
                pod = self.cluster.objects.pop(key)["spec"]["template"]
                self.assertEqual(pod["spec"]["serviceAccountName"], "app-aidash-migration")
                self.assertFalse(pod["spec"]["automountServiceAccountToken"])
                selected = pod["metadata"]["labels"]
                # With the writers at zero, the Job Pod must match its own required term.
                for required in pod["spec"]["affinity"].get("podAffinity", {}).get("requiredDuringSchedulingIgnoredDuringExecution", []):
                    self.assertLessEqual(required["labelSelector"]["matchLabels"].items(), selected.items())
                # Never selected by the backend Service or the writer drain.
                self.assertEqual(selected["app.kubernetes.io/component"], "migration")
                self.assertEqual("aidash.run/co-located" in selected, colocated)

    def test_retry_waits_for_an_in_flight_migration_job_before_starting_another(self):
        # A reconciliation interrupted after creating its Job leaves it running.
        self.cluster.put({
            "kind": "Deployment", "metadata": {"name": "app-aidash-server", "namespace": "aidash-test"},
            "spec": {"replicas": 0, "template": {"metadata": {"labels": {}}, "spec": {
                "containers": [{"name": "aidash", "args": ["server"]}],
            }}},
        })
        previous = ("job", "aidash-test", "migrate-previous")
        self.cluster.put({"kind": "Job", "metadata": {"name": previous[2], "namespace": previous[1], "labels": {"app.kubernetes.io/instance": "app", "app.kubernetes.io/component": "migration"}}, "status": {"active": 1}})

        def jobs():
            return [key for key in self.cluster.objects if key[0] == "job"]

        # Still running at the deadline: no second Job shares its RWO claims.
        with patch.object(kube.time, "monotonic", side_effect=[0, 1000]), self.assertRaises(RuntimeError):
            kube.migrate(self.cluster, "test", "a" * 40)
        self.assertEqual(jobs(), [previous])

        def finish(_):
            self.assertEqual(jobs(), [previous])
            self.cluster.objects[previous]["status"] = {"failed": 1}

        with patch.object(kube.time, "sleep", side_effect=finish) as sleep:
            kube.migrate(self.cluster, "test", "a" * 40)
        sleep.assert_called_once()
        (created,) = [key for key in jobs() if key != previous]
        self.assertEqual(self.cluster.objects[created]["metadata"]["labels"]["app.kubernetes.io/component"], "migration")

    def test_managed_deployment_handoff_survives_render_migration_and_reload(self):
        descriptor = {"offering": "cloud", "key": {"kms":
            "projects/fixture/locations/us-central1/keyRings/federation/cryptoKeys/deployment/cryptoKeyVersions/1"}}
        output = dict(OUTPUT, runtime_secret="test", server_service_account="server@fixture", worker_service_account="worker@fixture")
        release = {"images": {kind: f"registry.example/{kind}@sha256:" + "a" * 64 for kind in ("app", "control", "sandbox")}}
        settings = kube.materialize(self.cluster, "test", PROJECT, output, dict(RUNTIME, deployment=descriptor))
        values = kube.app_values(self.cluster, "test", output, release, "a" * 40, settings)
        self.assertEqual(values["deployment"]["settings"], descriptor)
        rendered = subprocess.check_output([
            "helm", "template", "--kube-version", "1.37.0", "app", str(kube.APP_CHART), "--namespace", "aidash-test", "-f", "-",
        ], input=json.dumps(values).encode())
        objects = [obj for obj in yaml.safe_load_all(rendered) if obj]
        self.workloads(edge=0, writers=0)
        for obj in objects:
            if obj["kind"] in {"Deployment", "ConfigMap"}:
                obj["metadata"]["namespace"] = "aidash-test"
                self.cluster.put(obj)
        server = self.cluster.get("deployment", "app-aidash-server", "aidash-test")["spec"]["template"]["spec"]
        worker = self.cluster.get("deployment", "app-aidash-worker", "aidash-test")["spec"]["template"]["spec"]
        kube.migrate(self.cluster, "test", "a" * 40)
        job = next(obj for key, obj in self.cluster.objects.items() if key[0] == "job")
        migration = job["spec"]["template"]["spec"]
        for pod in (server, worker, migration):
            container = pod["containers"][0]
            self.assertIn({"name": "AIDASH_DEPLOYMENT_SETTINGS", "value": "/etc/aidash/deployment-settings/settings.json"}, container["env"])
            self.assertIn({"name": "deployment-settings", "mountPath": "/etc/aidash/deployment-settings", "readOnly": True}, container["volumeMounts"])
            self.assertIn({"name": "deployment-settings", "configMap": {"name": "app-aidash-deployment-settings"}}, pod["volumes"])
        # Reload uses the same installed descriptor and pinned image. Management
        # commands executed inside either role inherit this startup environment.
        self.cluster.releases[("aidash-test", "app")] = values
        kube.reload(self.cluster, "test", output, settings)
        reloaded = self.cluster.values("aidash-test", "app")
        self.assertEqual(reloaded["deployment"]["settings"], descriptor)
        self.assertEqual(reloaded["image"], values["image"])
        with self.assertRaisesRegex(Refused, "rollover"):
            kube.reload(self.cluster, "test", output, dict(settings, deployment={"offering": "cloud"}))

    def test_protected_home_composes_independent_jobs_and_migration_network_access(self):
        output = dict(OUTPUT, server_service_account="server@fixture", worker_service_account="worker@fixture",
                      memory_recovery={"required": True, "history_bucket": "fixture-history", "archive_bucket": "fixture-archives",
                                       "backup_service_account": "backup@fixture", "prune_service_account": "prune@fixture"})
        release = {"images": {kind: f"registry.example/{kind}@sha256:" + "a" * 64 for kind in ("app", "control", "sandbox")}}
        values = kube.app_values(self.cluster, "test", output, release, "a" * 40, {"provider": None, "gcip": None})
        protection = values["memoryRecovery"]["protection"]
        self.assertTrue(protection["required"])
        self.assertEqual(protection["historyBucket"], "fixture-history")
        self.assertEqual(protection["archiveBucket"], "fixture-archives")
        self.assertNotIn("existingSecret", protection)
        self.assertEqual(protection["pruneServiceAccount"]["annotations"]["iam.gke.io/gcp-service-account"], "prune@fixture")
        full_release = {"images": {kind: f"registry.example/{kind}@sha256:" + "a" * 64 for kind in IMAGE_KINDS}}
        rendered = []
        for chart, name, chart_values in (
            (kube.APP_CHART, "app", values),
            (kube.ENV_CHART, "env", kube.env_values("test", output, full_release, {"provider": None, "gcip": None})),
        ):
            manifest = subprocess.check_output(["helm", "template", "--kube-version", "1.37.0", name, str(chart), "-f", "-"], input=json.dumps(chart_values).encode())
            rendered.extend(obj for obj in yaml.safe_load_all(manifest) if obj)
        ingress = next(obj for obj in rendered if obj["kind"] == "NetworkPolicy" and obj["metadata"]["name"].endswith("-dependencies"))["spec"]["ingress"]
        for job in (obj for obj in rendered if obj["kind"] == "CronJob" and "-memory-" in obj["metadata"]["name"]):
            labels = job["spec"]["jobTemplate"]["spec"]["template"]["metadata"]["labels"]
            allowed = set()
            for rule in ingress:
                for source in rule["from"]:
                    selector = source["podSelector"]
                    matches = selector.get("matchLabels", {}).items() <= labels.items() and all(
                        expression['operator'] == "In" and labels.get(expression["key"]) in expression["values"]
                        for expression in selector.get("matchExpressions", [])
                    )
                    if matches:
                        allowed.update(port["port"] for port in rule["ports"])
            self.assertEqual(allowed, {5432}, job["metadata"]["name"] + " needs PostgreSQL without unauthenticated NATS")
        self.cluster.put({
            "kind": "Deployment", "metadata": {"name": "app-aidash-server", "namespace": "aidash-test"},
            "spec": {"replicas": 0, "template": {"metadata": {"labels": {}}, "spec": {"containers": [{
                "name": "aidash", "env": [{"name": "AIDASH_MEMORY_RECOVERY_REQUIRED", "value": "true"}],
            }]}}},
        })
        kube.migrate(self.cluster, "test", "a" * 40)
        (job,) = [value for key,value in self.cluster.objects.items() if key[0] == "job"]
        self.assertEqual(job["spec"]["template"]["metadata"]["labels"]["aidash.run/metadata-server"], "allowed")
        with self.assertRaisesRegex(Refused, "protection"):
            kube.app_values(self.cluster, "production", {**output, "memory_recovery": {"required": False}}, release, "a" * 40, {"provider": None, "gcip": None})

    def test_egress_gateway_follows_the_tenant_secret_broker_on_a_reserved_service_ip(self):
        output = dict(OUTPUT, server_service_account="server@fixture", worker_service_account="worker@fixture")
        release = {"images": {kind: f"registry.example/{kind}@sha256:" + "a" * 64 for kind in IMAGE_KINDS}}
        external = {"AIDASH_PROVIDER_FINGERPRINT_KEY": "f" * 32}

        def provider(identity, tenant_secret_broker=True):
            store = {"kind": "secret_manager", "byok_project_id": "aidash-byok", "environment_id": identity}
            broker = {"endpoint": f"https://{identity}-broker.example", "issuer": "worker", "audience": identity, "kid": "1"}
            tenant = {"endpoint": f"https://{identity}-tsec.example", "issuer": "server", "audience": f"{identity}-tsec", "kid": "1"}
            return kube.provider_settings({"fingerprint_key": {"env": "AIDASH_PROVIDER_FINGERPRINT_KEY"}, "store": store,
                                           "broker": broker, "tenant_secret_broker": tenant if tenant_secret_broker else None}, external)

        # Without a Tenant Secret broker there is nothing the gateway may attach on Cloud.
        for settings in ({"provider": None, "gcip": None}, {"provider": provider("develop", False), "gcip": None}):
            values = kube.app_values(self.cluster, "develop", output, release, "a" * 40, settings)
            self.assertEqual(values["execution"]["egress"], {"enabled": False})
        values = kube.app_values(self.cluster, "develop", output, release, "a" * 40, {"provider": provider("develop"), "gcip": None})
        self.assertEqual(values["execution"]["egress"], {"enabled": True, "clusterIP": "10.48.0.200",
                                                       "ipGroups": {}, "suspended": True})
        manifest = subprocess.check_output(["helm", "template", "--kube-version", "1.37.0", "app", str(kube.APP_CHART), "-f", "-"], input=json.dumps(values).encode())
        service = next(obj for obj in yaml.safe_load_all(manifest) if obj and obj["kind"] == "Service" and obj["metadata"]["name"] == "app-egress")
        self.assertEqual(service["spec"]["clusterIP"], "10.48.0.200")
        # Preview Environments run no broker, so they have no reserved address either.
        with self.assertRaisesRegex(Refused, "reserved Service IP"):
            kube.app_values(self.cluster, "pr-2", output, release, "a" * 40, {"provider": provider("pr-2"), "gcip": None})
        # Every reserved address sits in the static band of the clusters' Service range,
        # and Environments sharing the nonproduction cluster never share one.
        cluster_tf = (Path(__file__).resolve().parents[1] / "environments/cluster.tf").read_text()
        self.assertIn('ip_cidr_range = "10.48.0.0/20"', cluster_tf)
        self.assertTrue(all(address.startswith("10.48.0.") for address in kube.EGRESS_CLUSTER_IPS.values()))
        nonproduction = [address for identity, address in kube.EGRESS_CLUSTER_IPS.items() if identity != kube.PRODUCTION]
        self.assertEqual(len(nonproduction), len(set(nonproduction)))

    def test_existing_journal_claim_keeps_its_bound_storage_class(self):
        output = dict(OUTPUT, server_service_account="server@fixture", worker_service_account="worker@fixture")
        release = {"images": {kind: f"registry.example/{kind}@sha256:" + "a" * 64 for kind in ("app", "control", "sandbox")}}
        settings = {"provider": None, "gcip": None}
        fresh = kube.app_values(self.cluster, "test", output, release, "a" * 40, settings)
        self.assertEqual(fresh["execution"]["runner"]["journal"], {"storageClassName": kube.STORAGE_CLASS})
        self.cluster.put({
            "kind": "PersistentVolumeClaim",
            "metadata": {"name": kube.JOURNAL_CLAIM, "namespace": "aidash-test"},
            "spec": {"storageClassName": "former-default", "accessModes": ["ReadWriteOnce"]},
            "status": {"phase": "Bound"},
        })
        upgraded = kube.app_values(self.cluster, "test", output, release, "a" * 40, settings)
        self.assertEqual(upgraded["execution"]["runner"]["journal"], {"storageClassName": "former-default"})
        self.assertEqual(self.cluster.get("persistentvolumeclaim", kube.JOURNAL_CLAIM, "aidash-test")["spec"]["storageClassName"], "former-default")
        self.cluster.put({
            "kind": "PersistentVolumeClaim",
            "metadata": {"name": kube.JOURNAL_CLAIM, "namespace": "aidash-test"},
            "spec": {"accessModes": ["ReadWriteOnce"]},
            "status": {"phase": "Bound"},
        })
        static = kube.app_values(self.cluster, "test", output, release, "a" * 40, settings)
        self.assertEqual(static["execution"]["runner"]["journal"], {"storageClassName": ""})

    def test_protect_selects_everything_but_the_ledger_claim_and_is_idempotent(self):
        kube.prepare(self.cluster, "production")
        # Without a backup plan the CRD may not exist, so nothing is applied for it.
        self.assertIsNone(self.cluster.get("protectedapplication", "aidash", "aidash-production"))
        kube.prepare(self.cluster, "production", protected=True)
        application = self.cluster.get("protectedapplication", "aidash", "aidash-production")
        self.assertEqual(application["apiVersion"], "gkebackup.gke.io/v1")
        self.assertEqual(application["spec"]["resourceSelection"], {"type": "Selector", "selector": {"matchExpressions": [
            {"key": "aidash.run/backup", "operator": "NotIn", "values": ["exclude"]},
        ]}})
        # A claim created before protection gains the label; no other claim does.
        self.assertEqual(self.cluster.get("persistentvolumeclaim", "memory-recovery", "aidash-production")["metadata"]["labels"], {"aidash.run/backup": "exclude"})
        self.assertNotIn("labels", self.cluster.get("persistentvolumeclaim", "capability-objects", "aidash-production")["metadata"])
        before = (application, self.cluster.get("persistentvolumeclaim", "memory-recovery", "aidash-production"))
        with patch.object(self.cluster, "patch", wraps=self.cluster.patch) as patched:
            kube.protect(self.cluster, "production")
        patched.assert_not_called()
        self.assertEqual(before, (self.cluster.get("protectedapplication", "aidash", "aidash-production"), self.cluster.get("persistentvolumeclaim", "memory-recovery", "aidash-production")))

    def test_protect_labels_a_claim_that_predates_the_label(self):
        namespace = "aidash-production"
        self.cluster.dynamic_claim(namespace, "memory-recovery")
        self.assertNotIn("labels", self.cluster.get("persistentvolumeclaim", "memory-recovery", namespace)["metadata"])
        kube.protect(self.cluster, "production")
        self.assertEqual(self.cluster.get("persistentvolumeclaim", "memory-recovery", namespace)["metadata"]["labels"], {"aidash.run/backup": "exclude"})

    def test_only_the_ledger_claim_is_created_with_the_exclusion_label(self):
        labelled = {name for name, size in kube.CLAIMS.items() if "labels" in kube.claim("aidash-production", name, size)["metadata"]}
        self.assertEqual(labelled, {"memory-recovery"})

    def test_production_is_never_created_on_zonal_disks(self):
        # Class parameters are immutable; a zonal class would keep the zone a
        # single point of failure, so production refuses to start on it.
        kube.prepare(self.cluster, "test")
        with self.assertRaisesRegex(Refused, "differs"):
            kube.prepare(self.cluster, "production")
        single = FakeCluster([])
        single.zones = ["us-central1-a"]
        with self.assertRaisesRegex(Refused, "two zones"):
            kube.prepare(single, "production")

    def migration_job(self, identity, people=None, fork=False):
        """Run the migration Job and return it with every Secret applied meanwhile."""
        namespace = kube.namespace_of(identity)
        kind, name = kube.target(identity, kube.SERVER).split("/", 1)
        self.cluster.put({
            "kind": kind.capitalize(), "metadata": {"name": name, "namespace": namespace},
            "spec": {"replicas": 0, "template": {"metadata": {"labels": {}}, "spec": {"containers": [{
                "name": "aidash", "args": ["server"], "env": [], "volumeMounts": [],
                "envFrom": [{"secretRef": {"name": "app-runtime"}}],
            }]}}},
        })
        applied = []
        apply = self.cluster.apply
        self.cluster.apply = lambda manifest: (applied.append(manifest), apply(manifest))[1]
        kube.migrate(self.cluster, identity, "a" * 40, people, fork)
        (key,) = [key for key in self.cluster.objects if key[0] == "job"]
        job = self.cluster.objects.pop(key)
        return job["spec"]["template"]["spec"], [item for item in applied if item["kind"] == "Secret"]

    def test_production_migration_loads_no_demo_data(self):
        spec, applied = self.migration_job("production", people='{"people": []}')
        (container,) = spec["containers"]
        self.assertNotIn("demo-data", container["args"][0])
        self.assertFalse(any(item["name"] == "AIDASH_DEMO_DATA_ENABLED" for item in container["env"]))
        self.assertNotIn("volumes", spec)
        self.assertEqual(applied, [])
        self.assertIsNone(self.cluster.get("secret", kube.DEMO_SECRET, "aidash-production"))

    def test_other_environments_load_the_structure_without_people(self):
        spec, applied = self.migration_job("test")
        (container,) = spec["containers"]
        self.assertTrue(container["args"][0].endswith(" && aidash demo-data --from /app/deploy/demo-data/structure.json"))
        # The Job inherits the server's app-runtime envFrom, which
        # `materialize` gives the enabled flag to on non-production.
        self.assertEqual(container["envFrom"], [{"secretRef": {"name": "app-runtime"}}])
        self.assertNotIn("volumes", spec)
        self.assertEqual(container["volumeMounts"], [])
        self.assertEqual(applied, [])

    def test_people_reach_only_the_migration_job_and_are_removed_afterwards(self):
        people = '{"people": [{"email": "alex@example.test"}]}'
        spec, applied = self.migration_job("test", people=people)
        (container,) = spec["containers"]
        self.assertTrue(container["args"][0].endswith(
            " && aidash demo-data --from /app/deploy/demo-data/structure.json"
            " --people /run/aidash/demo-data/people.json"
        ))
        self.assertEqual(spec["volumes"], [{"name": "demo-data", "secret": {"secretName": "app-demo-data"}}])
        self.assertEqual(container["volumeMounts"], [
            {"name": "demo-data", "mountPath": "/run/aidash/demo-data", "readOnly": True},
        ])
        (manifest,) = applied
        self.assertEqual(manifest["metadata"], {"name": "app-demo-data", "namespace": "aidash-test"})
        self.assertEqual(base64.b64decode(manifest["data"]["people.json"]).decode(), people)
        # The server and worker templates are untouched, and the people do not stay behind.
        server = self.cluster.get("deployment", "app-aidash-server", "aidash-test")["spec"]["template"]["spec"]
        self.assertNotIn("volumes", server)
        self.assertIsNone(self.cluster.get("secret", "app-demo-data", "aidash-test"))

    def test_fork_never_receives_people_and_loses_a_stale_secret(self):
        self.cluster.put(kube.secret("aidash-test", "app-demo-data", {"people.json": "{}"}, environment=False))
        spec, applied = self.migration_job("test", people='{"people": []}', fork=True)
        (container,) = spec["containers"]
        self.assertNotIn("--people", container["args"][0])
        self.assertIn("aidash demo-data --from", container["args"][0])
        self.assertNotIn("volumes", spec)
        self.assertEqual(applied, [])
        self.assertIsNone(self.cluster.get("secret", "app-demo-data", "aidash-test"))

    def test_unconfigured_environment_loses_a_stale_secret(self):
        self.cluster.put(kube.secret("aidash-test", "app-demo-data", {"people.json": "{}"}, environment=False))
        spec, _ = self.migration_job("test")
        self.assertNotIn("volumes", spec)
        self.assertIsNone(self.cluster.get("secret", "app-demo-data", "aidash-test"))

    def test_failed_migration_still_removes_the_people(self):
        self.cluster.put({
            "kind": "Deployment", "metadata": {"name": "app-aidash-server", "namespace": "aidash-test"},
            "spec": {"replicas": 0, "template": {"metadata": {"labels": {}}, "spec": {"containers": [{"name": "aidash"}]}}},
        })
        with patch.object(kube, "wait_job", return_value=False), self.assertRaises(RuntimeError):
            kube.migrate(self.cluster, "test", "a" * 40, '{"people": []}')
        self.assertIsNone(self.cluster.get("secret", "app-demo-data", "aidash-test"))


class MemoryScheduleTests(unittest.TestCase):
    def setUp(self):
        self.cluster = FakeCluster([])
        self.namespace = "aidash-test"
        self.jobs = ("app-aidash-memory-backup", "app-aidash-memory-prune")
        self.settings = {"provider": None, "gcip": None}
        self.output = dict(OUTPUT, server_service_account="server@fixture", worker_service_account="worker@fixture",
                           memory_recovery={"required": True, "history_bucket": "fixture-history", "archive_bucket": "fixture-archives",
                                            "backup_service_account": "backup@fixture", "prune_service_account": "prune@fixture"})
        self.release = {"images": {kind: f"registry.example/{kind}@sha256:" + "a" * 64 for kind in IMAGE_KINDS}}
        kube.prepare(self.cluster, "test")
        kube.materialize(self.cluster, "test", PROJECT, self.output, RUNTIME)
        upgrade = self.cluster.upgrade

        def install(namespace, name, chart, values):
            upgrade(namespace, name, chart, values)
            if chart == kube.APP_CHART:
                # Use the actual chart's schedules, including upgrade resets.
                manifest = subprocess.check_output(["helm", "template", "--kube-version", "1.37.0", name, str(chart), "--namespace", namespace, "-f", "-"],
                                                   input=json.dumps(values).encode())
                for obj in yaml.safe_load_all(manifest):
                    if obj and obj["kind"] == "CronJob":
                        obj["metadata"]["namespace"] = namespace
                        self.cluster.put(obj)

        context = patch.object(self.cluster, "upgrade", install)
        context.start()
        self.addCleanup(context.stop)

    def assert_suspended(self, suspended):
        for name in self.jobs:
            self.assertIs(self.cluster.get("cronjob", name, self.namespace)["spec"].get("suspend"), suspended, name)

    def deploy(self):
        kube.deploy(self.cluster, "test", self.output, self.release, "a" * 40, self.settings)

    def test_schedules_wait_for_migrations_and_maintenance_role(self):
        for step in ("migrate", "memory_role"):
            original = getattr(kube, step)

            def initializing(*args, _original=original, **kwargs):
                self.assert_suspended(True)
                return _original(*args, **kwargs)

            context = patch.object(kube, step, initializing)
            context.start()
            self.addCleanup(context.stop)
        self.deploy()
        self.assert_suspended(False)

    def test_failed_migration_or_maintenance_role_leaves_schedules_suspended(self):
        for step in ("migrate", "memory_role"):
            with self.subTest(step=step):
                self.cluster.failures.clear()
                self.cluster.fail((step, "test"), RuntimeError("initialization failed"))
                with self.assertRaisesRegex(RuntimeError, "initialization failed"):
                    self.deploy()
                self.assert_suspended(True)

    def test_reload_resumes_only_after_successful_maintenance_role(self):
        self.deploy()
        original = kube.memory_role

        def initialize(*args):
            self.assert_suspended(True)
            return original(*args)

        with patch.object(kube, "memory_role", initialize):
            kube.reload(self.cluster, "test", self.output, self.settings)
        self.assert_suspended(False)
        self.cluster.fail(("memory_role", "test"), RuntimeError("role failed"))
        with self.assertRaisesRegex(RuntimeError, "role failed"):
            kube.reload(self.cluster, "test", self.output, self.settings)
        self.assert_suspended(True)

    def test_gateway_replicas_follow_writer_start_and_stop(self):
        self.deploy()
        labels = {"app.kubernetes.io/instance": "app", "app.kubernetes.io/component": "egress"}
        for name in ("app-egress", "app-egress-dedicated"):
            self.cluster.workload("deployment", self.namespace, name, 0, metadata={"labels": labels})
        kube.start_writers(self.cluster, "test")
        for name in ("app-egress", "app-egress-dedicated"):
            self.assertEqual(self.cluster.get("deployment", name, self.namespace)["spec"]["replicas"], 1)
        kube.stop(self.cluster, "test")
        for name in ("app-egress", "app-egress-dedicated"):
            self.assertEqual(self.cluster.get("deployment", name, self.namespace)["spec"]["replicas"], 0)

    def test_stop_suspends_every_schedule_before_shutting_down_dependencies(self):
        self.deploy()
        scale = self.cluster.scale

        def shutdown(*args):
            self.assert_suspended(True)
            self.assertTrue(self.cluster.get("cronjob", kube.ACTIVITY, self.namespace)["spec"]["suspend"])
            return scale(*args)

        with patch.object(self.cluster, "scale", shutdown):
            kube.stop(self.cluster, "test")
        self.assert_suspended(True)



class AdmissionTests(unittest.TestCase):
    """The edge restores the controller-owned desired state when it restarts."""

    def setUp(self):
        self.calls = []
        self.cluster = FakeCluster(self.calls)
        self.events = []
        apply, execute = self.cluster.apply, self.cluster.exec

        def recorded_apply(manifest):
            if manifest["metadata"]["name"] == kube.ADMISSION:
                self.events.append(("state", manifest["data"]["state"]))
            apply(manifest)

        def recorded_exec(namespace, target, container, *command, data=None):
            if container == "admission":
                self.events.append(("edge", command[-1].rsplit("/", 1)[1]))
            return execute(namespace, target, container, *command, data=data)

        for context in (
            patch.object(self.cluster, "apply", recorded_apply), patch.object(self.cluster, "exec", recorded_exec),
            patch.object(kube.time, "sleep"), patch.object(kube.time, "time", return_value=10000),
        ):
            context.start()
            self.addCleanup(context.stop)
        self.cluster.put({"kind": "Namespace", "metadata": {"name": "aidash-test"}})
        self.cluster.workload("deployment", "aidash-test", "env-environment-edge", 1)

    def state(self):
        return self.cluster.get("configmap", kube.ADMISSION, "aidash-test")["data"]["state"]

    def test_partial_failure_leaves_a_restarted_edge_closed(self):
        kube.admission(self.cluster, "test", "open")
        self.cluster.fail(("admission", "test", "close"), RuntimeError("exec unavailable"))
        with self.assertRaisesRegex(RuntimeError, "exec unavailable"):
            kube.admission(self.cluster, "test", "close")
        self.assertEqual(self.state(), "closed")
        self.cluster.fail(("admission", "test", "open"), RuntimeError("exec unavailable"))
        with self.assertRaisesRegex(RuntimeError, "exec unavailable"):
            kube.admission(self.cluster, "test", "open")
        self.assertEqual(self.state(), "closed")

    def test_seal_stop_and_deploy_never_leave_an_open_state_behind(self):
        for name in ("app-aidash-server", "app-aidash-worker", "app-execution-runner"):
            self.cluster.workload("deployment", "aidash-test", name, 1)
        self.cluster.put({"kind": "CronJob", "metadata": {"name": kube.ACTIVITY, "namespace": "aidash-test"}, "spec": {}})
        self.cluster.put({"kind": "ConfigMap", "metadata": {"name": kube.ACTIVITY, "namespace": "aidash-test"}})
        kube.admission(self.cluster, "test", "open")
        self.events.clear()
        self.assertTrue(kube.seal(self.cluster, "test"))
        # Closed durably before the live gate, and both before any writer drains.
        self.assertEqual(self.events, [("state", "closed"), ("edge", "close")])
        self.assertLess(self.calls.index(("admission", "test", "close")), self.calls.index(("scale", "test", "server", 0)))
        # A forced stop skips the seal; it still leaves the next edge closed.
        kube.admission(self.cluster, "test", "open")
        kube.stop(self.cluster, "test")
        self.assertEqual(self.state(), "closed")
        # A stopped Environment seals without Pods and keeps the state closed.
        self.desired("open")
        self.assertTrue(kube.seal(self.cluster, "test"))
        self.assertEqual(self.state(), "closed")
        # A deploy starts every new edge closed until readiness opens it.
        self.desired("open")
        release = {"images": {kind: f"registry.example/{kind}@sha256:" + "a" * 64 for kind in IMAGE_KINDS}}
        output = dict(OUTPUT, server_service_account="server@fixture", worker_service_account="worker@fixture")
        self.events.clear()
        kube.deploy(self.cluster, "test", output, release, "a" * 40, {"provider": None, "gcip": None})
        self.assertEqual(self.events, [("state", "closed")])
        self.assertEqual(self.state(), "closed")
        # Roles exist before the migration Job logs in as the owner; the observer's
        # role is granted only after migration created its tables.
        self.assertLess(self.calls.index(("legacy_ownership", "test")), self.calls.index(("database_roles", "test")))
        self.assertLess(self.calls.index(("database_roles", "test")), self.calls.index(("pgroonga", "test")))
        self.assertLess(self.calls.index(("pgroonga", "test")), self.calls.index(("migrate", "test")))
        self.assertLess(self.calls.index(("migrate", "test")), self.calls.index(("observer_role", "test")))
        self.assertIn("/usr/local/share/aidash/workload-roles.sql", self.cluster.role_sql["aidash-test"])
        sql = self.cluster.sql["aidash-test"]
        self.assertEqual(sql, kube.observer_sql())
        self.assertIn("PASSWORD NULL", sql)
        self.assertIn("GRANT pg_read_all_stats TO aidash_observer;", sql)
        self.assertIn("NOSUPERUSER", sql)
        granted = next(line for line in sql.splitlines() if line.startswith("GRANT SELECT ON TABLE"))
        self.assertIn("run_leases", granted)
        self.assertEqual(granted, "GRANT SELECT ON TABLE " + ", ".join(kube.OBSERVER_TABLES) + " TO aidash_observer;")
        self.assertNotIn("GRANT ALL", sql)

    def desired(self, state):
        kube.desired_admission(self.cluster, "aidash-test", state)


if __name__ == "__main__":
    unittest.main()
