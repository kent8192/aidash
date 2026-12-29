# SPDX-FileCopyrightText: 2026 kent8192
# SPDX-License-Identifier: BUSL-1.1
# See enterprise/LICENSE.

"""Kubernetes boundary: private credentials, secret transport and stateless workloads."""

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

OUTPUT = {
    "workload_root": WORKLOAD_ROOT,
    "egress_service_account": "egress@example.test",
    "hostname": "pr-2.aidash.run",
    "runtime_secret": "pr-2",
    "provider_credentials": None,
}
RUNTIME = {"AIDASH_OIDC_CLIENT_ID": "client", "AIDASH_OIDC_CLIENT_SECRET": "client-secret"}
RANDOM_HOST = "0123456789abcdef" * 2 + ".preview.aidash.run"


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
                    name: base64.b64encode(f"{name}-token".encode()).decode()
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
            self.assertEqual(os.listdir(directory), ["kubeconfig"])
        stdin = b"".join(data or b"" for _, data, _ in commands)
        argv = json.dumps([[str(arg) for arg in args] for args, _, _ in commands])
        for value in ("sk-private", "client-secret", "framework-token"):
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
        self.assertFalse(any("exec" in args for args, _, _ in commands))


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

    def test_oidc_defaults_and_legacy_fingerprint_rename(self):
        legacy = "l" * 32
        self.assertEqual(self.materialize(dict(RUNTIME, AIDASH_SECRET_PROVIDER_FINGERPRINT=legacy))["gcip"], None)
        runtime = self.cluster.secret("aidash-pr-2", "app-runtime")
        self.assertEqual(runtime["AIDASH_OIDC_ISSUER"], "https://accounts.google.com")
        self.assertEqual(runtime["AIDASH_OIDC_PUBLIC_ORIGIN"], "https://pr-2.aidash.run")
        self.assertEqual(runtime["AIDASH_PROVIDER_FINGERPRINT_KEY"], legacy)
        # The Egress gateway reads this entry alone, so it must not tell the framework key.
        self.assertRegex(runtime["AIDASH_APP_API_TOKEN_KEY"], "^[0-9a-f]{64}$")
        self.assertNotEqual(runtime["AIDASH_APP_API_TOKEN_KEY"], runtime["REINHARDT_SECRET_KEY"])
        self.assertNotIn("AIDASH_SECRET_PROVIDER_FINGERPRINT", runtime)
        self.assertNotIn("NATS_URL", runtime)
        tokens = self.cluster.secret("aidash-pr-2", "aidash-identity")
        self.assertIsNone(self.cluster.get("secret", "env-activity", "aidash-pr-2"))
        self.assertIsNone(self.cluster.get("secret", "app-runner", "aidash-pr-2"))
        self.assertEqual(set(tokens), {"framework"})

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

    def test_existing_identity_gains_missing_tokens_once_and_keeps_its_tokens(self):
        existing = {name: name[0] * 64 for name in ("database", "api", "runner")}
        manifest = kube.secret("aidash-pr-2", "aidash-identity", existing, environment=False)
        manifest["metadata"]["resourceVersion"] = "7"
        self.cluster.put(manifest)
        applied = []
        apply = self.cluster.apply

        def recorded_apply(manifest):
            applied.append(manifest)
            apply(manifest)

        with patch.object(self.cluster, "apply", recorded_apply):
            self.materialize(RUNTIME)
        tokens = self.cluster.secret("aidash-pr-2", "aidash-identity")
        self.assertEqual(tokens, {"framework": hashlib.sha256(("aidash-framework:" + existing["api"]).encode()).hexdigest()})
        identity_update = next(m for m in applied if m["metadata"]["name"] == "aidash-identity")
        self.assertEqual(identity_update["metadata"]["resourceVersion"], "7")

    def test_gcip_is_public_chart_settings_without_oidc_defaults(self):
        gcip = {
            "project_id": PROJECT, "web_api_key": "public", "public_origin": "https://pr-2.aidash.run",
            "tenant_bindings": {"pool": "acme"}, "providers": {}, "password_sign_up": [],
            "sign_in_domains": {"acme.example": "pool"},
        }
        settings = self.materialize({"dashboard": {"gcip": gcip}})
        self.assertEqual(settings["gcip"], {"dashboard": {"gcip": gcip}})
        self.assertFalse(any(key.startswith("AIDASH_OIDC_") for key in self.cluster.secret("aidash-pr-2", "app-runtime")))

    def test_a_shared_pool_alone_is_a_managed_gcip_tenant_for_a_random_origin(self):
        output = dict(OUTPUT, hostname=RANDOM_HOST)
        gcip = {
            "project_id": PROJECT, "web_api_key": "public", "public_origin": "https://" + RANDOM_HOST,
            "tenant_bindings": {},
        }
        with self.assertRaises(Refused):
            self.materialize({"dashboard": {"gcip": gcip}}, output)
        shared = dict(gcip, shared_pool="shared-pool")
        settings = self.materialize({"dashboard": {"gcip": shared}}, output)
        self.assertEqual(settings["gcip"], {"dashboard": {"gcip": shared}})
        with self.assertRaises(Refused):
            self.materialize({"dashboard": {"gcip": dict(gcip, shared_pool=["shared-pool"])}}, output)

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
        self.assertEqual(edge["firebaseProject"], "")

    def test_edge_serves_the_firebase_helper_only_when_the_settings_select_it(self):
        release = {"images": {kind: f"registry.example/{kind}@sha256:" + "a" * 64 for kind in IMAGE_KINDS}}
        gcip = {"project_id": PROJECT, "web_api_key": "public", "public_origin": "https://pr-2.aidash.run", "tenant_bindings": {}}
        for selected, expected in [(None, ""), ({}, ""), ({"auth_helper": "firebase"}, ""), ({"auth_helper": "public_origin"}, PROJECT)]:
            with self.subTest(selected=selected):
                dashboard = None if selected is None else {"gcip": dict(gcip, **selected)}
                settings = {"provider": None, "gcip": kube.gcip_settings(PROJECT, OUTPUT, dashboard)}
                self.assertEqual(kube.env_values("pr-2", OUTPUT, release, settings)["edge"]["firebaseProject"], expected)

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


class WildcardTlsTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.files = TemporaryDirectory()
        cls.directory = Path(cls.files.name)
        for name, host in [("preview", "*.preview.aidash.run"), ("fixed", "aidash.run"), ("other", "*.aidash.run")]:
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

    def test_fixed_host_edge_tls_secret_validates_hostname_san(self):
        cluster = FakeCluster([])
        certificate = (self.directory / "fixed.crt").read_text()
        key = (self.directory / "fixed.key").read_text()
        kube.install_edge_tls(cluster, "production", "aidash.run", certificate, key)
        tls = cluster.get("secret", "aidash-edge-tls", "aidash-production")
        self.assertEqual(tls["type"], "kubernetes.io/tls")
        self.assertEqual(cluster.secret("aidash-production", "aidash-edge-tls"), {"tls.crt": certificate, "tls.key": key})
        with self.assertRaises(Refused):
            kube.install_edge_tls(cluster, "production", "test.aidash.run", certificate, key)

    def test_rotation_restarts_an_existing_edge_without_exposing_key_in_its_spec(self):
        cluster = FakeCluster([])
        cluster.workload("deployment", "aidash-develop", "env-environment-edge", 1)
        certificate = (self.directory / "preview.crt").read_text()
        key = (self.directory / "preview.key").read_text()
        kube.install_preview_tls(cluster, "develop", certificate, key)
        first = cluster.get("deployment", "env-environment-edge", "aidash-develop")["spec"]["template"]["metadata"]["annotations"]
        with patch.object(cluster, "patch", wraps=cluster.patch) as restart, patch.object(cluster, "rollout", wraps=cluster.rollout) as readiness:
            self.assertFalse(kube.install_preview_tls(cluster, "develop", certificate, key))
        restart.assert_not_called()
        readiness.assert_called_once_with("aidash-develop", kube.EDGE)
        rotated = subprocess.check_output([
            "openssl", "x509", "-in", str(self.directory / "preview.crt"),
            "-signkey", str(self.directory / "preview.key"), "-set_serial", "2", "-days", "2",
        ], stderr=subprocess.DEVNULL).decode()
        self.assertTrue(kube.install_preview_tls(cluster, "develop", rotated, key))
        spec = cluster.get("deployment", "env-environment-edge", "aidash-develop")["spec"]
        self.assertNotEqual(spec["template"]["metadata"]["annotations"], first)
        self.assertNotIn(key, json.dumps(spec))

    def test_random_edge_renders_static_secret_only_in_caddy_and_no_tls_disk(self):
        release = {"images": {kind: f"registry.example/{kind}@sha256:" + "a" * 64 for kind in IMAGE_KINDS}}
        output = dict(OUTPUT, hostname=RANDOM_HOST)
        settings = {"gcip": {"dashboard": {"gcip": {"project_id": PROJECT}}}, "provider": None}
        rendered = subprocess.check_output([
            "helm", "template", "--kube-version", "1.37.0", "env", str(kube.ENV_CHART), "--namespace", "aidash-pr-2", "-f", "-",
        ], input=json.dumps(kube.env_values("pr-2", output, release, settings)).encode())
        objects = [obj for obj in yaml.safe_load_all(rendered) if obj]
        edge = next(obj for obj in objects if obj["kind"] == "Deployment" and obj["metadata"]["name"] == "env-environment-edge")
        pod = edge["spec"]["template"]["spec"]
        tls = next(volume for volume in pod["volumes"] if volume["name"] == "edge-tls")
        self.assertEqual(tls["secret"]["secretName"], "aidash-preview-tls")
        self.assertEqual([c["name"] for c in pod["containers"]], ["caddy"])
        mounts = [mount for mount in pod["containers"][0]["volumeMounts"] if mount["name"] == "edge-tls"]
        self.assertEqual(len(mounts), 1)
        self.assertTrue(mounts[0]["readOnly"])
        self.assertFalse(any(obj["kind"] in {"PersistentVolumeClaim", "StatefulSet", "CronJob"} for obj in objects))
        caddy = next(obj for obj in objects if obj["kind"] == "ConfigMap" and "Caddyfile" in obj["data"])["data"]["Caddyfile"]
        self.assertIn("auto_https off", caddy)
        self.assertIn("tls /etc/aidash-edge-tls/tls.crt /etc/aidash-edge-tls/tls.key", caddy)
        self.assertIn("@origin host " + RANDOM_HOST, caddy)
        self.assertIn("header >Referrer-Policy no-referrer", caddy)
        self.assertIn("respond 404", caddy)


class SealAndMigrationTests(unittest.TestCase):
    def setUp(self):
        self.calls = []
        self.cluster = FakeCluster(self.calls)
        for context in (patch.object(kube.time, "sleep"), patch.object(kube.time, "time", return_value=10000)):
            context.start()
            self.addCleanup(context.stop)
        self.cluster.put({"kind": "Namespace", "metadata": {"name": "aidash-test"}})
        self.cluster.put({"kind": "Namespace", "metadata": {"name": "aidash-test-sandbox"}})

    def workloads(self, edge, writers, dependencies=1):
        for name, replicas in (
            ("app-aidash-server", writers), ("app-aidash-worker", writers),
            ("app-execution-runner", dependencies), ("env-environment-edge", edge),
            ("env-environment-nats", dependencies),
        ):
            self.cluster.workload("deployment", "aidash-test", name, replicas)

    def test_environment_without_live_pods_is_already_sealed(self):
        self.workloads(edge=0, writers=0, dependencies=0)
        self.assertTrue(kube.seal(self.cluster, "test"))
        self.assertTrue(kube.seal(self.cluster, "pr-9"))
        self.assertEqual(self.calls, [])
        self.assertEqual(self.cluster.replicas("aidash-test", "deployment", "app-aidash-server"), 0)

    def test_seal_gates_stateless_edge_before_draining_writers(self):
        self.workloads(edge=1, writers=1, dependencies=1)
        self.assertTrue(kube.seal(self.cluster, "test"))
        self.assertEqual(self.calls, [
            ("scale", "test", "edge", 0), ("scale", "test", "server", 0), ("scale", "test", "worker", 0),
        ])
        self.assertEqual(self.cluster.replicas("aidash-test", "deployment", "env-environment-edge"), 0)
        self.assertEqual(self.cluster.replicas("aidash-test", "deployment", "app-aidash-server"), 0)
        self.assertEqual(self.cluster.replicas("aidash-test", "deployment", "app-aidash-worker"), 0)

    def test_leftover_issuer_pod_cannot_block_a_seal_or_count_as_a_writer(self):
        issuer = {"metadata": {"labels": {"app.kubernetes.io/component": "bootstrap-issuer"}},
                  "status": {"phase": "Running", "containerStatuses": [{"state": {"running": {}}}]}}
        def items(kind, namespace, selector=None):
            return [issuer] if kind == "pods" and selector is None else []
        with patch.object(self.cluster, "items", items):
            self.assertEqual(kube.live_pods(self.cluster, "aidash-test"), [])
            self.assertTrue(kube.seal(self.cluster, "test"))
        self.assertEqual(self.calls, [])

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
        self.cluster.releases[("aidash-test", "app")] = values
        kube.reload(self.cluster, "test", output, settings)
        reloaded = self.cluster.values("aidash-test", "app")
        self.assertEqual(reloaded["deployment"]["settings"], descriptor)
        self.assertEqual(reloaded["image"], values["image"])
        with self.assertRaisesRegex(Refused, "rollover"):
            kube.reload(self.cluster, "test", output, dict(settings, deployment={"offering": "cloud"}))

    def test_protected_home_composes_independent_jobs_and_gcs_ledger(self):
        output = dict(OUTPUT, server_service_account="server@fixture", worker_service_account="worker@fixture",
                      storage={"capabilities_bucket": "aidash-test-capabilities", "memory_recovery_bucket": "aidash-test-memory-ledger"},
                      memory_recovery={"required": True, "history_bucket": "fixture-history", "archive_bucket": "fixture-archives",
                                       "backup_service_account": "backup@fixture", "prune_service_account": "prune@fixture"})
        release = {"images": {kind: f"registry.example/{kind}@sha256:" + "a" * 64 for kind in ("app", "control", "sandbox")}}
        values = kube.app_values(self.cluster, "test", output, release, "a" * 40, {"provider": None, "gcip": None})
        self.assertEqual(values["memoryRecovery"]["backend"], "gcs")
        self.assertEqual(values["memoryRecovery"]["bucket"], "aidash-test-memory-ledger")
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
        self.assertFalse(any(obj["kind"] in {"PersistentVolumeClaim", "StatefulSet"} for obj in rendered))
        nats_ingress = next(obj for obj in rendered if obj["kind"] == "NetworkPolicy" and obj["metadata"]["name"].endswith("-dependencies"))["spec"]["ingress"]
        for job in (obj for obj in rendered if obj["kind"] == "CronJob" and "-memory-" in obj["metadata"]["name"]):
            labels = job["spec"]["jobTemplate"]["spec"]["template"]["metadata"]["labels"]
            for rule in nats_ingress:
                for source in rule["from"]:
                    selector = source["podSelector"]
                    matches = selector.get("matchLabels", {}).items() <= labels.items() and all(
                        expression["operator"] == "In" and labels.get(expression["key"]) in expression["values"]
                        for expression in selector.get("matchExpressions", [])
                    )
                    self.assertFalse(matches, job["metadata"]["name"] + " must not reach unauthenticated NATS")
        self.cluster.put({
            "kind": "Deployment", "metadata": {"name": "app-aidash-server", "namespace": "aidash-test"},
            "spec": {"replicas": 0, "template": {"metadata": {"labels": {}}, "spec": {"containers": [{
                "name": "aidash", "env": [{"name": "AIDASH_MEMORY_RECOVERY_REQUIRED", "value": "true"}],
            }]}}},
        })
        kube.migrate(self.cluster, "test", "a" * 40)
        (job,) = [value for key, value in self.cluster.objects.items() if key[0] == "job"]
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
        cluster_tf = (Path(__file__).resolve().parents[1] / "environments/cluster.tf").read_text()
        self.assertIn('ip_cidr_range = "10.48.0.0/20"', cluster_tf)
        self.assertTrue(all(address.startswith("10.48.0.") for address in kube.EGRESS_CLUSTER_IPS.values()))
        nonproduction = [address for identity, address in kube.EGRESS_CLUSTER_IPS.items() if identity != kube.PRODUCTION]
        self.assertEqual(len(nonproduction), len(set(nonproduction)))

    def test_stateless_production_uses_deployments_cloud_sql_iam_and_gcs(self):
        cloudsql = {
            "instance_name": "aidash-production",
            "connection_name": f"{PROJECT}:us-central1:aidash-production",
            "private_ip": "10.40.2.10",
            "database_name": "aidash_production",
            "iam_users": {
                "owner": "aidash-production-server@aidash-fixture.iam",
                "server": "aidash-production-server@aidash-fixture.iam",
                "worker": "aidash-production-worker@aidash-fixture.iam",
                "runner": "aidash-production-runner@aidash-fixture.iam",
                "egress": "aidash-production-egress@aidash-fixture.iam",
                "preview": "aidash-production-preview@aidash-fixture.iam",
                "memoryRecovery": "aidash-production-mem-backup@aidash-fixture.iam",
                "memoryRecoveryPrune": "aidash-production-mem-prune@aidash-fixture.iam",
            },
        }
        output = dict(
            OUTPUT,
            hostname="aidash.run",
            runtime_secret="production",
            server_service_account="server@fixture",
            migration_service_account="migration@fixture",
            worker_service_account="worker@fixture",
            runner_service_account="runner@fixture",
            preview_service_account="preview@fixture",
            cloudsql=cloudsql,
            storage={
                "capabilities_bucket": "aidash-production-capabilities",
                "memory_recovery_bucket": "aidash-production-memory-ledger",
            },
            memory_recovery={
                "required": True,
                "history_bucket": "fixture-history",
                "archive_bucket": "fixture-archives",
                "backup_service_account": "backup@fixture",
                "prune_service_account": "prune@fixture",
            },
        )
        release = {"images": {kind: f"registry.example/{kind}@sha256:" + "a" * 64 for kind in IMAGE_KINDS}}
        settings = {"provider": None, "gcip": None}
        app_vals = kube.app_values(self.cluster, "production", output, release, "a" * 40, settings)
        env_vals = kube.env_values("production", output, release, settings)
        self.assertNotIn("workloadKind", app_vals)
        self.assertNotIn("highAvailability", app_vals)
        self.assertEqual(app_vals["database"]["authMode"], "cloud_sql_iam")
        self.assertEqual(app_vals["database"]["host"], "10.40.2.10")
        self.assertEqual(app_vals["capabilities"]["storage"], {"type": "gcs", "bucket": "aidash-production-capabilities"})
        self.assertEqual(app_vals["memoryRecovery"]["backend"], "gcs")
        self.assertEqual(app_vals["memoryRecovery"]["bucket"], "aidash-production-memory-ledger")
        self.assertEqual(app_vals["execution"]["runner"]["replicas"], 2)
        self.assertEqual(app_vals["execution"]["pods"]["storageClassName"], "standard-rwo")
        self.assertEqual(env_vals["nats"]["replicas"], 3)
        self.assertEqual(env_vals["edge"]["replicas"], 2)
        self.assertEqual(env_vals["edge"]["tlsSecret"], kube.EDGE_TLS_SECRET)

        rendered = subprocess.check_output(
            ["helm", "template", "--kube-version", "1.37.0", "app", str(kube.APP_CHART), "--namespace", "aidash-production", "-f", "-"],
            input=json.dumps(app_vals).encode(),
        )
        objects = [obj for obj in yaml.safe_load_all(rendered) if obj]
        self.assertFalse(any(obj["kind"] in {"PersistentVolumeClaim", "StatefulSet"} for obj in objects))
        server = next(obj for obj in objects if obj["kind"] == "Deployment" and obj["metadata"]["name"] == "app-aidash-server")
        server["metadata"]["namespace"] = "aidash-production"
        self.cluster.put(server)
        kube.migrate(self.cluster, "production", "a" * 40, output=output)
        (key,) = [key for key in self.cluster.objects if key[0] == "job"]
        (container,) = self.cluster.objects.pop(key)["spec"]["template"]["spec"]["containers"]
        env_map = {item["name"]: item["value"] for item in container["env"] if "value" in item}
        # Provisioning and the servers must ask for the same stream copies.
        self.assertEqual(env_map["AIDASH_ACTIVATION_REPLICAS"], str(env_vals["nats"]["replicas"]))
        self.assertEqual(env_map["AIDASH_DATABASE_AUTH_MODE"], "cloud_sql_iam")
        self.assertEqual(env_map["AIDASH_EXPECTED_DATABASE_ROLE"], "aidash_owner")
        self.assertEqual(
            env_map["DATABASE_URL"],
            "postgres://aidash-production-server%40aidash-fixture.iam@10.40.2.10:5432/aidash_production?sslmode=require",
        )
        self.assertEqual(
            app_vals["workloadServiceAccountAnnotations"]["migration"],
            {"iam.gke.io/gcp-service-account": "migration@fixture"},
        )
        expected_role_maps = " ".join(
            f"--iam-role-map {k}={v}" for k, v in sorted(cloudsql["iam_users"].items())
        )
        self.assertEqual(
            container["args"],
            [
                f'aidash setup-roles --superuser-url "$DATABASE_URL" {expected_role_maps} '
                "&& aidash migrate && aidash memory-recovery init-if-missing && aidash activation-provision"
            ],
        )

    def test_prepare_and_protect_create_zero_pvcs(self):
        kube.prepare(self.cluster, "production")
        self.assertIsNone(self.cluster.get("protectedapplication", "aidash", "aidash-production"))
        self.assertEqual(self.cluster.items("persistentvolumeclaims", "aidash-production"), [])
        kube.prepare(self.cluster, "production", protected=True)
        application = self.cluster.get("protectedapplication", "aidash", "aidash-production")
        self.assertEqual(application["apiVersion"], "gkebackup.gke.io/v1")
        self.assertEqual(application["spec"]["resourceSelection"], {"type": "Selector", "selector": {"matchExpressions": [
            {"key": "aidash.run/backup", "operator": "NotIn", "values": ["exclude"]},
        ]}})
        self.assertEqual(self.cluster.items("persistentvolumeclaims", "aidash-production"), [])

    def migration_job(self, identity, people=None, fork=False):
        """Run the migration Job and return it with every Secret applied meanwhile."""
        namespace = kube.namespace_of(identity)
        self.cluster.put({
            "kind": "Deployment", "metadata": {"name": "app-aidash-server", "namespace": namespace},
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

    def test_schedules_wait_for_migrations(self):
        original = kube.migrate

        def initializing(*args, **kwargs):
            self.assert_suspended(True)
            return original(*args, **kwargs)

        with patch.object(kube, "migrate", initializing):
            self.deploy()
        self.assert_suspended(False)

    def test_failed_migration_leaves_schedules_suspended(self):
        self.cluster.fail(("migrate", "test"), RuntimeError("initialization failed"))
        with self.assertRaisesRegex(RuntimeError, "initialization failed"):
            self.deploy()
        self.assert_suspended(True)

    def test_reload_resumes_schedules_after_writers_start(self):
        self.deploy()
        kube.reload(self.cluster, "test", self.output, self.settings)
        self.assert_suspended(False)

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
            return scale(*args)

        with patch.object(self.cluster, "scale", shutdown):
            kube.stop(self.cluster, "test")
        self.assert_suspended(True)


class DatabaseRoleTests(unittest.TestCase):
    """Migrations log in as the owner; servers as a role row-level security binds (#262)."""

    def test_roles_are_unprivileged_and_the_server_holds_only_dml(self):
        sql = (Path(__file__).resolve().parents[4] / "deploy/postgres/workload-roles.sql").read_text()
        self.assertIn("NOBYPASSRLS INHERIT PASSWORD NULL", sql)
        self.assertIn("GRANT aidash_dml TO aidash_worker, aidash_server", sql)
        self.assertIn("SELECT, INSERT, UPDATE, DELETE ON TABLES TO aidash_server", sql)
        self.assertIn("REVOKE SELECT, INSERT, UPDATE, DELETE ON TABLES FROM aidash_dml", sql)
        self.assertNotIn("GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO aidash_dml", sql)
        self.assertNotIn("TRUNCATE", sql)
        self.assertNotIn("GRANT ALL", sql)


class EdgeGateTests(unittest.TestCase):
    """Stateless Caddy edge gates and opens traffic via Deployment scaling (ADR 0276)."""

    def setUp(self):
        self.calls = []
        self.cluster = FakeCluster(self.calls)
        self.cluster.put({"kind": "Namespace", "metadata": {"name": "aidash-test"}})
        self.cluster.workload("deployment", "aidash-test", "env-environment-edge", 1)
        self.cluster.workload("deployment", "aidash-test", "app-aidash-server", 1)
        self.cluster.workload("deployment", "aidash-test", "app-aidash-worker", 1)
        self.cluster.workload("deployment", "aidash-test", "app-execution-runner", 1)

    def test_gate_and_open_edge_scale_stateless_edge_deployment(self):
        kube.gate(self.cluster, "test")
        self.assertEqual(self.cluster.replicas("aidash-test", "deployment", "env-environment-edge"), 0)
        kube.open_edge(self.cluster, "test")
        self.assertEqual(self.cluster.replicas("aidash-test", "deployment", "env-environment-edge"), 1)
        self.assertEqual(self.calls, [("scale", "test", "edge", 0), ("scale", "test", "edge", 1)])

    def test_quiesce_stops_edge_writers_and_runner(self):
        self.assertTrue(kube.quiesce(self.cluster, "test"))
        self.assertEqual(self.calls, [
            ("scale", "test", "edge", 0),
            ("scale", "test", "server", 0),
            ("scale", "test", "worker", 0),
            ("scale", "test", "runner", 0),
        ])

    def test_deploy_starts_edge_at_zero_until_open_edge(self):
        release = {"images": {kind: f"registry.example/{kind}@sha256:" + "a" * 64 for kind in IMAGE_KINDS}}
        output = dict(OUTPUT, server_service_account="server@fixture", worker_service_account="worker@fixture")
        kube.deploy(self.cluster, "test", output, release, "a" * 40, {"provider": None, "gcip": None})
        self.assertEqual(self.cluster.replicas("aidash-test", "deployment", "env-environment-edge"), 0)
        self.assertEqual(self.cluster.replicas("aidash-test", "deployment", "app-aidash-server"), 0)
        kube.start_writers(self.cluster, "test")
        kube.open_edge(self.cluster, "test")
        self.assertEqual(self.cluster.replicas("aidash-test", "deployment", "app-aidash-server"), 1)
        self.assertEqual(self.cluster.replicas("aidash-test", "deployment", "env-environment-edge"), 1)

    def test_environment_output_exports_every_controller_key(self):
        import ast
        from pathlib import Path
        import re

        root = Path(__file__).resolve().parents[1]
        tf = (root / "environments" / "main.tf").read_text()
        match = re.search(r'output\s+"environments"\s*\{(.*?)\n\}', tf, re.S)
        self.assertIsNotNone(match, 'missing output "environments" block in environments/main.tf')
        exported = set(re.findall(r'^\s{4}([a-z_]+)\s*=', match.group(1), re.M))

        consumed = set()
        for path in sorted((root / "control").glob("*.py")):
            tree = ast.parse(path.read_text(), filename=str(path))
            for node in ast.walk(tree):
                if (
                    isinstance(node, ast.FunctionDef)
                    and path.name == "controller.py"
                    and node.name == "fence_plan"
                ):
                    continue
                if isinstance(node, ast.Subscript):
                    if isinstance(node.value, ast.Name) and node.value.id == "output":
                        if isinstance(node.slice, ast.Constant) and isinstance(node.slice.value, str):
                            consumed.add(node.slice.value)
                elif isinstance(node, ast.Call) and isinstance(node.func, ast.Attribute):
                    if (
                        isinstance(node.func.value, ast.Name)
                        and node.func.value.id == "output"
                        and node.func.attr == "get"
                        and node.args
                        and isinstance(node.args[0], ast.Constant)
                        and isinstance(node.args[0].value, str)
                    ):
                        consumed.add(node.args[0].value)

        # fence_plan reads Terraform plan output_changes.{before,after}; exclude it
        # cleanly by collecting non-fence_plan nodes only.
        consumed -= {"before", "after"}
        self.assertTrue(consumed, "expected controller to read environment output keys")
        missing = sorted(consumed - exported)
        self.assertEqual(missing, [], f"control/*.py reads keys missing from output.environments: {missing}")


if __name__ == "__main__":
    unittest.main()
