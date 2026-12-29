# SPDX-FileCopyrightText: 2026 kent8192
# SPDX-License-Identifier: BUSL-1.1
# See enterprise/LICENSE.

"""Kubernetes/Helm boundary for stateless Environments on GKE (ADR 0276-0279).

Charts come only from this trusted checkout. Secrets reach the cluster through
kubectl stdin; Helm values files never contain secret material.
"""

import base64
from copy import deepcopy
from datetime import datetime, timezone
import hashlib
import json
import os
from pathlib import Path
import re
import secrets
from tempfile import TemporaryDirectory
import time
from urllib.parse import urlsplit

from cloud import bounded_timeout, private_json, run
from policy import ENVIRONMENT, Refused

ROOT = Path(__file__).resolve().parents[4]
APP_CHART = ROOT / "deploy/helm/aidash"
ENV_CHART = ROOT / "enterprise/infra/gcp/helm/environment"

PRODUCTION = "production"
PREVIEW_TLS_SECRET = "aidash-preview-tls"
EDGE_TLS_SECRET = "aidash-edge-tls"
PREVIEW_HOST = re.compile(r"[a-f0-9]{32}\.preview\.aidash\.run")
PROTECTED_APPLICATION = "aidash"
# Demo data: the structure ships in the image; the people come from a Secret
# mounted only into the migration Job (ADR 0080).
DEMO_STRUCTURE = "/app/deploy/demo-data/structure.json"
DEMO_PEOPLE_DIR = "/run/aidash/demo-data"
DEMO_SECRET = "app-demo-data"
# Every standing Kubernetes workload is a stateless Deployment (ADR 0276).
SERVER = "deployment/app-aidash-server"
WORKER = "deployment/app-aidash-worker"
RUNNER = "deployment/app-execution-runner"
EDGE = "deployment/env-environment-edge"
NATS = "deployment/env-environment-nats"
BOOTSTRAP_ISSUER = "app-bootstrap-issuer"
DRAIN_SECONDS = 300
MEMORY_SCHEDULES = ("app-aidash-memory-backup", "app-aidash-memory-prune")
LOAD_BALANCER = "env-environment-edge"
WRITER_PODS = "app.kubernetes.io/instance=app,app.kubernetes.io/component in (server,worker)"
MIGRATION = "app.kubernetes.io/instance=app,app.kubernetes.io/component=migration"
EGRESS_PODS = "app.kubernetes.io/instance=app,app.kubernetes.io/component=egress"
RUNNER_PODS = "aidash.run/runner=app"
EDGE_PODS = "aidash.run/edge=env"
WRITER_REPLICAS = 1
LABEL = "aidash.run/environment"
DEFAULT_TOLERATIONS = [
    {"key": "node.kubernetes.io/not-ready", "operator": "Exists", "effect": "NoExecute", "tolerationSeconds": 30},
    {"key": "node.kubernetes.io/unreachable", "operator": "Exists", "effect": "NoExecute", "tolerationSeconds": 30},
]
LEGACY_FINGERPRINT_KEY = "AIDASH_SECRET_PROVIDER_FINGERPRINT"
EGRESS_CLUSTER_IPS = {"develop": "10.48.0.200", "test": "10.48.0.201", PRODUCTION: "10.48.0.200"}
RUNTIME_KEYS = {
    "AIDASH_PROVIDER_FINGERPRINT_KEY",
    "AIDASH_OIDC_CLIENT_ID",
    "AIDASH_OIDC_CLIENT_SECRET",
    "AIDASH_OIDC_SESSION_ABSOLUTE_SECONDS",
    "AIDASH_OIDC_SESSION_IDLE_SECONDS",
}
GCIP_KEYS = {
    "project_id", "web_api_key", "public_origin", "shared_pool", "tenant_bindings",
    "providers", "password_sign_up", "auth_helper", "sign_in_domains", "mfa_mandatory",
    "session_absolute_seconds", "session_idle_seconds",
}
IDENTITY_TOKENS = ("framework",)
OWNER_ROLE = "aidash_owner"
SERVER_ROLE = "aidash_server"
MEMORY_ROLE = "aidash_memory_recovery"
DATABASE = "aidash_a"


class Cluster:
    """One private kubeconfig. Every method is a single kubectl/helm/gcloud command."""

    def __init__(self, config, cluster, directory):
        if cluster.get("project_id") != config["project_id"]:
            raise Refused("Cluster output belongs to another project")
        self.directory = Path(directory)
        self.project = cluster["project_id"]
        self.location = cluster["location"]
        self.pod_cidr = cluster["pod_cidr"]
        self.zones = list(cluster.get("zones") or [])
        self.kubeconfig = self.directory / "kubeconfig"
        os.close(os.open(self.kubeconfig, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600))
        run(
            "gcloud", "container", "clusters", "get-credentials", cluster["name"],
            "--location", self.location, "--project", self.project, "--dns-endpoint",
            env={"KUBECONFIG": str(self.kubeconfig)}, timeout=60,
        )

    def kubectl(self, *args, data=None, timeout=120):
        return run("kubectl", "--kubeconfig", self.kubeconfig, *args, data=data, timeout=timeout)

    def helm(self, *args, timeout=900):
        return run("helm", "--kubeconfig", self.kubeconfig, *args, timeout=timeout)

    @staticmethod
    def scope(namespace):
        return ("--namespace", namespace) if namespace else ()

    def get(self, kind, name, namespace=None):
        value = self.kubectl("get", kind, name, *self.scope(namespace), "--ignore-not-found", "-o", "json")
        return json.loads(value) if value.strip() else None

    def items(self, kind, namespace=None, selector=None):
        selection = ("--selector", selector) if selector else ()
        return json.loads(self.kubectl("get", kind, *self.scope(namespace), *selection, "-o", "json"))["items"]

    def apply(self, manifest):
        # Server-side apply keeps no last-applied annotation copy of Secret data.
        self.kubectl(
            "apply", "--server-side", "--field-manager=aidash-controller", "--force-conflicts",
            "-f", "-", data=json.dumps(manifest).encode(),
        )

    def create(self, manifest):
        self.kubectl("create", "-f", "-", data=json.dumps(manifest).encode())

    def delete(self, kind, name, namespace=None, timeout=600):
        self.kubectl(
            "delete", kind, name, *self.scope(namespace), "--ignore-not-found", "--wait=true",
            f"--timeout={int(timeout)}s", timeout=timeout + 30,
        )

    def patch(self, kind, name, body, namespace=None):
        self.kubectl("patch", kind, name, *self.scope(namespace), "--type", "merge", "-p", json.dumps(body))

    def scale(self, namespace, target, replicas):
        self.kubectl("scale", target, "--namespace", namespace, f"--replicas={int(replicas)}")

    def rollout(self, namespace, target, timeout=600):
        self.kubectl(
            "rollout", "status", target, "--namespace", namespace, f"--timeout={int(timeout)}s",
            timeout=timeout + 30,
        )

    def upgrade(self, namespace, release, chart, values):
        path = self.directory / f"{namespace}-{release}.values.json"
        private_json(path, values)
        try:
            self.helm(
                "upgrade", "--install", release, chart, "--namespace", namespace,
                "--values", path, "--timeout", "15m", "--server-side", "true", "--force-conflicts",
            )
        finally:
            path.unlink(missing_ok=True)

    def uninstall(self, namespace, release):
        self.helm("uninstall", release, "--namespace", namespace, "--ignore-not-found", "--wait", "--timeout", "10m")

    def values(self, namespace, release):
        return json.loads(self.helm("get", "values", release, "--namespace", namespace, "--output", "json"))


def connect(config, cluster, directory):
    return Cluster(config, cluster, directory)


def namespaces(identity):
    if not ENVIRONMENT.fullmatch(identity):
        raise Refused("Invalid environment identity")
    namespace = "aidash-" + identity
    return namespace, namespace + "-sandbox", namespace + "-trusted", namespace + "-installer"


def namespace_of(identity):
    return namespaces(identity)[0]


def wait_until(predicate, message, seconds=300, interval=5):
    deadline = time.monotonic() + seconds
    while not predicate():
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            raise RuntimeError(message)
        time.sleep(bounded_timeout(min(interval, remaining)))


def live_pods(cluster, namespace, selector=None):
    return [
        pod for pod in cluster.items("pods", namespace, selector)
        if pod.get("metadata", {}).get("labels", {}).get("app.kubernetes.io/component") != "bootstrap-issuer"
        and pod.get("status", {}).get("phase") not in {"Succeeded", "Failed"}
    ]


def exists(cluster, namespace, workload):
    kind, name = workload.split("/", 1)
    return cluster.get(kind, name, namespace) is not None


def secret(namespace, name, values, environment=True):
    # envFrom Secrets carry single-line environment strings only.
    for key, value in values.items():
        if environment and (
            not re.fullmatch(r"[A-Z][A-Z0-9_]*", key) or not isinstance(value, str) or any(c in value for c in "\r\n\x00")
        ):
            raise Refused("runtime configuration must contain single-line environment strings")
    return {
        "apiVersion": "v1", "kind": "Secret", "type": "Opaque",
        "metadata": {"name": name, "namespace": namespace},
        "data": {key: base64.b64encode(value.encode()).decode() for key, value in sorted(values.items())},
    }


def identity_tokens(cluster, namespace):
    value = cluster.get("secret", "aidash-identity", namespace)
    if value is None:
        cluster.create(secret(namespace, "aidash-identity", {
            name: secrets.token_hex(32) for name in IDENTITY_TOKENS
        }, environment=False))
        value = cluster.get("secret", "aidash-identity", namespace)
    data = value["data"]
    if "framework" in data:
        framework = base64.b64decode(data["framework"]).decode()
    elif "api" in data:
        legacy = base64.b64decode(data["api"]).decode()
        framework = hashlib.sha256(f"aidash-framework:{legacy}".encode()).hexdigest()
    else:
        framework = secrets.token_hex(32)
    tokens = {"framework": framework}
    if set(data) != set(tokens):
        manifest = secret(namespace, "aidash-identity", tokens, environment=False)
        manifest["metadata"]["resourceVersion"] = value["metadata"]["resourceVersion"]
        cluster.apply(manifest)
    return tokens


def install_tls_secret(cluster, identity, certificate_pem, private_key_pem, *, secret_name, expected_san):
    """Validate TLS certificate and key material and apply a read-only kubernetes.io/tls Secret."""
    namespace = namespace_of(identity)
    if any(not isinstance(value, str) or not value or len(value.encode()) > 1024 * 1024 or "\x00" in value
           for value in (certificate_pem, private_key_pem)):
        raise Refused("Invalid TLS certificate or private key")
    with TemporaryDirectory(prefix="aidash-edge-tls-") as directory:
        certificate = Path(directory) / "certificate.pem"
        private_key = Path(directory) / "private-key.pem"
        for path, value in ((certificate, certificate_pem), (private_key, private_key_pem)):
            with os.fdopen(os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600), "w") as file:
                file.write(value)
        try:
            alternatives = run("openssl", "x509", "-in", certificate, "-noout", "-ext", "subjectAltName", timeout=30).decode()
            names = re.findall(r"DNS:([^,\s]+)", alternatives)
            if expected_san not in names or (expected_san == "*.preview.aidash.run" and names != ["*.preview.aidash.run"]):
                raise Refused(f"TLS certificate must cover {expected_san}")
            dates = run("openssl", "x509", "-in", certificate, "-noout", "-dates", timeout=30).decode()
            validity = dict(line.split("=", 1) for line in dates.splitlines())
            start, end = (datetime.strptime(validity[field], "%b %d %H:%M:%S %Y %Z").replace(tzinfo=timezone.utc)
                          for field in ("notBefore", "notAfter"))
            if not start <= datetime.now(timezone.utc) < end:
                raise Refused("TLS certificate is outside its validity period")
            certificate_public = run("openssl", "x509", "-in", certificate, "-pubkey", "-noout", timeout=30)
            key_public = run("openssl", "pkey", "-in", private_key, "-pubout", timeout=30)
            if certificate_public.strip() != key_public.strip():
                raise Refused("TLS certificate and private key do not match")
        except (RuntimeError, ValueError, KeyError) as error:
            raise Refused("Invalid TLS certificate or private key") from error
    manifest = secret(namespace, secret_name, {"tls.crt": certificate_pem, "tls.key": private_key_pem}, environment=False)
    manifest["type"] = "kubernetes.io/tls"
    cluster.apply(manifest)
    edge = cluster.get("deployment", "env-environment-edge", namespace)
    if edge:
        digest = hashlib.sha256(certificate_pem.encode()).hexdigest()
        annotations = edge.get("spec", {}).get("template", {}).get("metadata", {}).get("annotations", {})
        changed = annotations.get("aidash.run/edge-tls-sha256") != digest
        if changed:
            cluster.patch("deployment", "env-environment-edge", {"spec": {"template": {"metadata": {"annotations": {
                "aidash.run/edge-tls-sha256": digest,
            }}}}}, namespace)
        cluster.rollout(namespace, EDGE)
        return changed
    return False


def install_preview_tls(cluster, identity, certificate_pem, private_key_pem):
    """Validate the managed wildcard and give its key only to the trusted edge."""
    if identity != "develop" and not identity.startswith("pr-"):
        raise Refused("Wildcard preview TLS is limited to staging and PR environments")
    return install_tls_secret(
        cluster, identity, certificate_pem, private_key_pem,
        secret_name=PREVIEW_TLS_SECRET, expected_san="*.preview.aidash.run",
    )


def install_edge_tls(cluster, identity, hostname, certificate_pem, private_key_pem):
    """Validate a fixed-host certificate and install it into the read-only edge TLS Secret."""
    return install_tls_secret(
        cluster, identity, certificate_pem, private_key_pem,
        secret_name=EDGE_TLS_SECRET, expected_san=hostname,
    )


def protect(cluster, identity):
    """Select what Backup for GKE backs up for stateless cluster configuration/Secrets."""
    namespace = namespace_of(identity)
    cluster.apply({
        "apiVersion": "gkebackup.gke.io/v1", "kind": "ProtectedApplication",
        "metadata": {"name": PROTECTED_APPLICATION, "namespace": namespace},
        "spec": {"resourceSelection": {"type": "Selector", "selector": {"matchExpressions": [
            {"key": "aidash.run/backup", "operator": "NotIn", "values": ["exclude"]},
        ]}}},
    })


def prepare(cluster, identity, protected=False):
    """Create the Environment namespace and identity Secret without provisioning PVCs."""
    namespace = namespace_of(identity)
    cluster.apply({
        "apiVersion": "v1", "kind": "Namespace",
        "metadata": {"name": namespace, "labels": {LABEL: identity}},
    })
    identity_tokens(cluster, namespace)
    if protected:
        protect(cluster, identity)


def provider_settings(descriptor, external):
    """Validate the managed Store/broker descriptor; key material never appears here."""
    if descriptor is None:
        descriptor = {"fingerprint_key": None, "store": None, "broker": None, "tenant_secret_broker": None}
    if isinstance(descriptor, dict) and set(descriptor) == {"fingerprint_key", "store", "broker"}:
        descriptor = dict(descriptor, tenant_secret_broker=None)
    if not isinstance(descriptor, dict) or set(descriptor) != {"fingerprint_key", "store", "broker", "tenant_secret_broker"}:
        raise Refused("invalid managed Provider Credential configuration")
    store = descriptor["store"]
    if store is not None:
        if (
            not isinstance(store, dict)
            or set(store) != {"kind", "byok_project_id", "environment_id"}
            or store["kind"] != "secret_manager"
            or not isinstance(store["byok_project_id"], str)
            or not re.fullmatch(r"[a-z][a-z0-9-]{4,28}[a-z0-9]", store["byok_project_id"])
            or not isinstance(store["environment_id"], str)
            or not ENVIRONMENT.fullmatch(store["environment_id"])
            or descriptor["fingerprint_key"] != {"env": "AIDASH_PROVIDER_FINGERPRINT_KEY"}
        ):
            raise Refused("invalid managed Secret Store")
        fingerprint = external.get("AIDASH_PROVIDER_FINGERPRINT_KEY")
        if not isinstance(fingerprint, str) or len(fingerprint.strip().encode()) < 32:
            raise Refused("BYOK requires a stable Provider Credential fingerprint key of at least 32 bytes")
    elif descriptor["fingerprint_key"] is not None:
        raise Refused("invalid managed Provider Credential configuration")
    broker = descriptor["broker"]
    if broker is not None and (
        store is None
        or not isinstance(broker, dict)
        or set(broker) != {"endpoint", "issuer", "audience", "kid"}
        or any(not isinstance(value, str) or not value for value in broker.values())
        or broker["audience"] != store["environment_id"]
    ):
        raise Refused("invalid managed Provider Credential broker")
    tenant_secret_broker = descriptor["tenant_secret_broker"]
    if tenant_secret_broker is not None and (
        store is None
        or not isinstance(tenant_secret_broker, dict)
        or set(tenant_secret_broker) != {"endpoint", "issuer", "audience", "kid"}
        or any(not isinstance(value, str) or not value for value in tenant_secret_broker.values())
        or tenant_secret_broker["audience"] != f"{store['environment_id']}-tsec"
    ):
        raise Refused("invalid managed Tenant Secret broker")
    return deepcopy(descriptor)


def gcip_settings(project, output, dashboard):
    """Only the managed public GCIP fragment; separate from runtime secrets."""
    if dashboard is None:
        if PREVIEW_HOST.fullmatch(output["hostname"]):
            raise Refused("Random preview origins require managed GCIP authentication")
        return None
    if not isinstance(dashboard, dict) or set(dashboard) != {"gcip"}:
        raise Refused("managed dashboard configuration must select GCIP only")
    settings = dashboard["gcip"]
    if not isinstance(settings, dict) or set(settings) - GCIP_KEYS:
        raise Refused("unsupported managed GCIP configuration")
    if (
        settings.get("project_id") != project
        or settings.get("public_origin") != "https://" + output["hostname"]
        or not isinstance(settings.get("web_api_key"), str)
        or not settings["web_api_key"].strip()
        or not isinstance(settings.get("tenant_bindings"), dict)
        or not isinstance(settings.get("shared_pool", ""), str)
        or not isinstance(settings.get("sign_in_domains", {}), dict)
        or settings.get("auth_helper", "firebase") not in {"firebase", "public_origin"}
    ):
        raise Refused("managed GCIP configuration must match this environment")
    if PREVIEW_HOST.fullmatch(output["hostname"]) and (
        settings.get("auth_helper", "firebase") != "firebase"
        or not (settings["tenant_bindings"] or settings.get("shared_pool"))
    ):
        raise Refused("Random preview origins require the fixed Firebase helper and a managed GCIP Tenant")
    return {"dashboard": {"gcip": deepcopy(settings)}}


def deployment_settings(cluster, identity, descriptor):
    """Public Cloud bootstrap settings; existing key schedules own all rollovers."""
    if (not isinstance(descriptor, dict) or descriptor.keys() - {"offering", "key"}
            or descriptor.get("offering") != "cloud"):
        raise Refused("managed Deployment settings accept only the Cloud Offering and optional key.kms")
    key = descriptor.get("key")
    if "key" in descriptor and (
        not isinstance(key, dict) or set(key) != {"kms"} or not isinstance(key["kms"], str)
        or len(key["kms"]) > 1024
        or not re.fullmatch(r"projects/[A-Za-z0-9_-]+/locations/[A-Za-z0-9_-]+/keyRings/[A-Za-z0-9_-]+/cryptoKeys/[A-Za-z0-9_-]+/cryptoKeyVersions/[1-9][0-9]*", key["kms"])
        or int(key["kms"].rsplit("/", 1)[1]) > 2**64 - 1
    ):
        raise Refused("deployment.key must contain only a full immutable KMS key-version reference")
    current = cluster.get("configmap", "app-aidash-deployment-settings", namespace_of(identity))
    if current:
        previous = json.loads(current["data"]["settings.json"])["deployment"]
        if previous["offering"] != descriptor["offering"]:
            raise Refused("an existing Deployment identity must retain its Offering")
        if previous.get("key") is not None and previous["key"] != key:
            raise Refused("the initial Deployment Key is immutable; use deployment-key rollover")
    return deepcopy(descriptor)


def common_auth_settings(output, dashboard, tls, external):
    """Opt-in Cloud sign-in. Return Secret files, never Helm or Terraform values."""
    if not isinstance(dashboard, dict) or "common_auth" not in dashboard:
        if tls is not None:
            raise Refused("common authentication TLS requires dashboard.common_auth")
        return None
    invalid = "invalid managed common authentication configuration"
    if set(dashboard) != {"oidc", "common_auth"} or PREVIEW_HOST.fullmatch(output["hostname"]):
        raise Refused(invalid)
    oidc, common = dashboard["oidc"], dashboard["common_auth"]
    if (not isinstance(oidc, dict) or set(oidc) != {"issuer", "public_origin"}
        or not isinstance(common, dict) or set(common) != {"grpc_endpoint", "server_domain", "source_issuers"}
        or external.get("AIDASH_OIDC_CLIENT_ID") != "cloud"
        or not isinstance(external.get("AIDASH_OIDC_CLIENT_SECRET"), str)
        or len(external["AIDASH_OIDC_CLIENT_SECRET"].strip()) < 32
        or oidc["public_origin"] != "https://" + output["hostname"]):
        raise Refused(invalid)

    def https_origin(value):
        if not isinstance(value, str):
            return False
        try:
            url = urlsplit(value)
            return (url.scheme == "https" and bool(url.hostname) and url.path == ""
                    and not (url.query or url.fragment or url.username or url.password)
                    and (url.port is None or 1 <= url.port <= 65535))
        except ValueError:
            return False

    sources = common["source_issuers"]
    if (not https_origin(oidc["issuer"]) or not https_origin(common["grpc_endpoint"])
        or not isinstance(common["server_domain"], str)
        or not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9.-]{0,252}", common["server_domain"])
        or not isinstance(sources, dict) or not sources
        or any(not isinstance(issuer, str) or not issuer.startswith("https://") or not isinstance(tenant, str)
               for issuer, tenant in sources.items())
        or not isinstance(tls, dict) or set(tls) != {"ca.pem", "cloud.pem", "cloud-key.pem"}
        or any(not isinstance(value, str) or not value.startswith("-----BEGIN ") for value in tls.values())):
        raise Refused(invalid)
    oidc_settings = dict(oidc, client_id="cloud", client_secret="${AIDASH_OIDC_CLIENT_SECRET}")
    for field, default in (("session_absolute_seconds", 2592000), ("session_idle_seconds", 604800)):
        value = external.get("AIDASH_OIDC_" + field.upper(), str(default))
        if not isinstance(value, str) or not value.isdecimal() or not 60 <= int(value) <= 2592000:
            raise Refused(invalid)
        oidc_settings[field] = int(value)
    if oidc_settings["session_idle_seconds"] > oidc_settings["session_absolute_seconds"]:
        raise Refused(invalid)
    common_settings = dict(common, ca_certificate_file="/run/auth-tls/ca.pem",
                           client_certificate_file="/run/auth-tls/cloud.pem",
                           client_private_key_file="/run/auth-tls/cloud-key.pem")
    common_settings.pop("source_issuers")
    sections = {"dashboard.oidc": oidc_settings, "dashboard.common_auth": common_settings}
    text = ""
    for section, values in sections.items():
        text += f"[{section}]\n" + "\n".join(f"{key} = {json.dumps(value)}" for key, value in values.items()) + "\n"
    text += "[dashboard.common_auth.source_issuers]\n"
    text += "\n".join(f"{json.dumps(issuer)} = {json.dumps(tenant)}" for issuer, tenant in sources.items()) + "\n"
    return dict(tls, **{"settings.toml": text})


def materialize(cluster, identity, project, output, runtime):
    """Write the runtime Secrets from the selected Secret Manager JSON; return chart settings."""
    namespace = namespace_of(identity)
    external = deepcopy(runtime)
    dashboard = external.pop("dashboard", None)
    deployment = deployment_settings(cluster, identity, external.pop("deployment", {"offering": "cloud"}))
    tls = external.pop("common_auth_tls", None)
    legacy = external.pop(LEGACY_FINGERPRINT_KEY, None)
    if legacy is not None:
        external.setdefault("AIDASH_PROVIDER_FINGERPRINT_KEY", legacy)
    common = common_auth_settings(output, dashboard, tls, external)
    if common is None and dashboard is not None and any(key.startswith("AIDASH_OIDC_") for key in external):
        raise Refused("GCIP and OIDC runtime configuration cannot coexist")
    if not all(key.startswith("AIDASH_SECRET_") or key in RUNTIME_KEYS for key in external):
        raise Refused("runtime secret may contain only Google client/session and provider credential configuration")
    gcip = None if common else gcip_settings(project, output, dashboard)
    if gcip is None and (not external.get("AIDASH_OIDC_CLIENT_ID") or not external.get("AIDASH_OIDC_CLIENT_SECRET")):
        raise Refused("Google OAuth client configuration is required")
    provider = provider_settings(output.get("provider_credentials"), external)
    root = output.get("workload_root") or {}
    if not root.get("kms_version") or not root.get("certificate_pem"):
        raise Refused("Provision the Environment's Workload root certificate and immutable KMS key version before deploy")
    cluster.apply({"apiVersion": "v1", "kind": "ConfigMap",
                   "metadata": {"name": "app-workload-trust", "namespace": namespace},
                   "data": {"ca.pem": root["certificate_pem"]}})
    tokens = identity_tokens(cluster, namespace)
    values = dict(external, REINHARDT_SECRET_KEY=tokens["framework"],
                  # The gateways get this one and never the framework key.
                  AIDASH_APP_API_TOKEN_KEY=hashlib.sha256(
                      f"aidash-app-api-tokens:{tokens['framework']}".encode()).hexdigest())
    if identity != PRODUCTION:
        values["AIDASH_DEMO_DATA_ENABLED"] = "true"
    if common:
        values.update(AIDASH_OIDC_ISSUER=dashboard["oidc"]["issuer"], AIDASH_OIDC_PUBLIC_ORIGIN=dashboard["oidc"]["public_origin"])
    elif gcip is None:
        values.update(AIDASH_OIDC_ISSUER="https://accounts.google.com", AIDASH_OIDC_PUBLIC_ORIGIN="https://" + output["hostname"])
    cluster.apply(secret(namespace, "app-runtime", values))
    if common:
        cluster.apply(secret(namespace, "app-common-auth", common, environment=False))
    return {"gcip": gcip, "provider": provider, "deployment": deployment, "common_auth": "app-common-auth" if common else ""}


def scheduling(identity):
    return {LABEL: identity}, [
        {"key": LABEL, "operator": "Equal", "value": identity, "effect": "NoSchedule"},
        *DEFAULT_TOLERATIONS,
    ]


def image(release, kind):
    value = release["images"][kind]
    if not re.fullmatch(r"[a-z0-9.-]+/[a-z0-9._/-]+@sha256:[a-f0-9]{64}", value):
        raise Refused("Every deployed image must be pinned by digest")
    return value


def egress(identity, provider, output):
    """Render operator-owned Egress IP groups from the applied infrastructure."""
    groups = output.get("egress_ip_groups", {})
    shared = output.get("egress_shared")
    if not (provider or {}).get("tenant_secret_broker"):
        if groups or shared:
            raise Refused("Egress IP groups require an enabled Egress gateway")
        return {"enabled": False}
    address = shared["clusterIP"] if shared else EGRESS_CLUSTER_IPS.get(identity)
    if address is None:
        raise Refused("The Egress gateway has no reserved Service IP for this Environment")
    settings = {"enabled": True, "clusterIP": address, "ipGroups": groups, "suspended": True}
    if shared:
        settings["sharedNodePool"] = True
    return settings


def nats_replicas(identity):
    """NATS servers, and the copies of each stream they keep (ADR 0276)."""
    return 3 if identity == PRODUCTION else 1


def app_values(cluster, identity, output, release, sha, settings):
    namespace, sandbox, trusted, installer = namespaces(identity)
    selector, tolerations = scheduling(identity)
    repository, digest = image(release, "app").split("@", 1)
    control = image(release, "control")

    def role(account):
        # Writers start only through start_writers, after migration and checks.
        return {"replicas": 0, "serviceAccount": {"annotations": {"iam.gke.io/gcp-service-account": account}}}

    storage = output.get("storage") or {}
    capabilities_bucket = storage.get("capabilities_bucket") or f"aidash-{identity}-capabilities"
    memory_ledger_bucket = storage.get("memory_recovery_bucket") or f"aidash-{identity}-memory-ledger"

    protection = output.get("memory_recovery", {"required": False})
    if identity == PRODUCTION and not protection.get("required"):
        raise Refused("Production requires independent Home ledger protection infrastructure")
    recovery = {"required": bool(protection.get("required"))}
    if recovery["required"]:
        if not all(protection.get(key) for key in ("history_bucket", "archive_bucket", "backup_service_account", "prune_service_account")):
            raise Refused("Home ledger protection infrastructure is incomplete")
        recovery.update(historyBucket=protection["history_bucket"], archiveBucket=protection["archive_bucket"],
                        backupServiceAccount={"annotations": {"iam.gke.io/gcp-service-account": protection["backup_service_account"]}},
                        pruneServiceAccount={"annotations": {"iam.gke.io/gcp-service-account": protection["prune_service_account"]}})

    cloudsql = output.get("cloudsql") or {}
    database_values = {}
    workload_certs = {"environmentRelease": "env", "kmsVersion": output["workload_root"]["kms_version"]}
    if cloudsql:
        database_values = {
            "authMode": "cloud_sql_iam",
            "host": cloudsql["private_ip"],
            "port": 5432,
            "iamUsers": cloudsql["iam_users"],
        }
        workload_certs["databaseName"] = cloudsql["database_name"]

    runner_annotations = {}
    if output.get("runner_service_account"):
        runner_annotations["iam.gke.io/gcp-service-account"] = output["runner_service_account"]
    service_account_annotations = {
        "egress-gateway": role(output["egress_service_account"])["serviceAccount"]["annotations"],
    }
    if output.get("migration_service_account"):
        service_account_annotations["migration"] = role(output["migration_service_account"])["serviceAccount"]["annotations"]
    if output.get("preview_service_account"):
        service_account_annotations["preview-gateway"] = {
            "iam.gke.io/gcp-service-account": output["preview_service_account"]
        }

    values = {
        "image": {"repository": repository, "digest": digest},
        "deployment": {"id": "aidash://" + output["runtime_secret"], "endpoint": "https://" + output["hostname"],
                       "settings": deployment_settings(cluster, identity, settings.get("deployment", {"offering": "cloud"}))},
        "workloadCertificates": workload_certs,
        "existingSecret": "app-runtime",
        "memoryRecovery": {
            "backend": "gcs",
            "bucket": memory_ledger_bucket,
            "protection": recovery,
        },
        "capabilities": {"storage": {"type": "gcs", "bucket": capabilities_bucket}},
        "frontend": {"enabled": False},
        "release": {"sourceSha": sha},
        "activation": {"replicas": nats_replicas(identity)},
        "trustedProxy": {"cidrs": [cluster.pod_cidr]},
        "backendIngress": {"podSelectors": [{"aidash.run/edge": "env"}]},
        "providerCredentials": {"settings": settings["provider"]},
        "gcip": {"settings": settings["gcip"]},
        "commonAuth": {"existingSecret": settings.get("common_auth", "")},
        "workloadServiceAccountAnnotations": service_account_annotations,
        "server": role(output["server_service_account"]),
        "worker": role(output["worker_service_account"]),
        "environment": {"nodeSelector": selector, "tolerations": tolerations},
        "execution": {
            "sandboxNamespace": sandbox,
            "trustedNamespace": trusted,
            "installerNamespace": installer,
            "createNamespaces": True,
            "sandboxImage": image(release, "sandbox"),
            "runtimeClass": {"create": True, "name": "aidash-gvisor-" + identity},
            "installer": {"enabled": True, "image": control},
            "guard": {"enabled": True, "image": control},
            # GKE's own CSI class. Task Layers must not share a Node's 50 GB boot disk (ADR 0278).
            "pods": {"storageClassName": "standard-rwo"},
            "runner": {
                "enabled": True,
                "replicas": 2 if identity == PRODUCTION else 1,
                "image": control,
                "serviceAccount": {"annotations": runner_annotations},
            },
            "egress": egress(identity, settings["provider"], output),
        },
    }
    if database_values:
        values["database"] = database_values
    return values


def env_values(identity, output, release, settings):
    selector, tolerations = scheduling(identity)
    gcip = (settings["gcip"] or {}).get("dashboard", {}).get("gcip", {})
    preview = bool(PREVIEW_HOST.fullmatch(output["hostname"]))
    return {
        "nodeSelector": selector,
        "tolerations": tolerations,
        "deploymentId": "aidash://" + output["runtime_secret"],
        "nats": {"image": image(release, "nats"), "replicas": nats_replicas(identity)},
        "edge": {
            "hostname": output["hostname"],
            "backend": "app-backend",
            "replicas": 2 if identity == PRODUCTION else 1,
            "caddyImage": image(release, "caddy"),
            "tlsSecret": PREVIEW_TLS_SECRET if preview else EDGE_TLS_SECRET,
            "loadBalancer": True,
            "firebaseProject": gcip["project_id"] if gcip.get("auth_helper") == "public_origin" else "",
        },
    }


def wait_job(cluster, namespace, name, seconds):
    deadline = time.monotonic() + seconds
    while True:
        status = (cluster.get("job", name, namespace) or {}).get("status", {})
        if status.get("succeeded"):
            return True
        if status.get("failed") or time.monotonic() >= deadline:
            return False
        time.sleep(bounded_timeout(3))


def drain(cluster, identity, workloads=(SERVER, WORKER), selector=WRITER_PODS):
    namespace = namespace_of(identity)
    if cluster.get("namespace", namespace) is None:
        return
    for workload in workloads:
        if exists(cluster, namespace, workload):
            cluster.scale(namespace, workload, 0)
    wait_until(lambda: not live_pods(cluster, namespace, selector), "Application Pods did not drain", DRAIN_SECONDS)


def egress_workloads(cluster, namespace):
    return [
        "deployment/" + deployment["metadata"]["name"]
        for deployment in cluster.items("deployment", namespace, EGRESS_PODS)
    ]


def stop_egress(cluster, namespace):
    for workload in egress_workloads(cluster, namespace):
        cluster.scale(namespace, workload, 0)
    wait_until(lambda: not live_pods(cluster, namespace, EGRESS_PODS),
               "Egress gateway Pods did not drain", 300)


def gate(cluster, identity):
    """Close public traffic by scaling the stateless Caddy edge Deployment to zero."""
    namespace = namespace_of(identity)
    if cluster.get("namespace", namespace) is None:
        return
    if exists(cluster, namespace, EDGE):
        cluster.scale(namespace, EDGE, 0)
        wait_until(lambda: not live_pods(cluster, namespace, EDGE_PODS), "Edge Pods did not stop", DRAIN_SECONDS)


def open_edge(cluster, identity):
    """Open public traffic by rolling out the stateless Caddy edge Deployment."""
    namespace = namespace_of(identity)
    replicas = 2 if identity == PRODUCTION else 1
    if exists(cluster, namespace, EDGE):
        cluster.scale(namespace, EDGE, replicas)
        cluster.rollout(namespace, EDGE)


def start_writers(cluster, identity):
    namespace = namespace_of(identity)
    replicas = 2 if identity == PRODUCTION else WRITER_REPLICAS
    for workload in (SERVER, WORKER):
        cluster.scale(namespace, workload, replicas)
    for workload in (SERVER, WORKER):
        cluster.rollout(namespace, workload)
        if workload == SERVER:
            delete_bootstrap_issuer(cluster, identity)
    for workload in egress_workloads(cluster, namespace):
        cluster.scale(namespace, workload, 1)
        cluster.rollout(namespace, workload)


def unseal(cluster, identity):
    start_writers(cluster, identity)
    open_edge(cluster, identity)


def seal(cluster, identity, force=False):
    """Close public edge ingress and gracefully drain writers (ADR 0276)."""
    namespace = namespace_of(identity)
    if cluster.get("namespace", namespace) is None:
        return True
    if not live_pods(cluster, namespace):
        return True
    gate(cluster, identity)
    drain(cluster, identity)
    return True


def quiesce(cluster, identity):
    """Fence old application authority: edge, writers, Runner and egress stop; no rollback."""
    namespace = namespace_of(identity)
    if cluster.get("namespace", namespace) is None:
        return True
    gate(cluster, identity)
    drain(cluster, identity)
    drain(cluster, identity, (RUNNER,), RUNNER_PODS)
    stop_egress(cluster, namespace)
    return True


def memory_schedules(cluster, identity, suspended):
    """Keep optional maintenance schedules behind database initialization and stop."""
    namespace = namespace_of(identity)
    for name in MEMORY_SCHEDULES:
        if cluster.get("cronjob", name, namespace) is not None:
            cluster.patch("cronjob", name, {"spec": {"suspend": suspended}}, namespace)


def delete_bootstrap_issuer(cluster, identity):
    namespace = namespace_of(identity)
    if cluster.get("job", BOOTSTRAP_ISSUER, namespace) is not None:
        cluster.delete("job", BOOTSTRAP_ISSUER, namespace)


def start_bootstrap_issuer(cluster, identity):
    namespace = namespace_of(identity)
    delete_bootstrap_issuer(cluster, identity)
    server = cluster.get("deployment", "app-aidash-server", namespace)
    template = deepcopy(server["spec"]["template"])
    labels = {"app.kubernetes.io/instance": "app", "app.kubernetes.io/component": "bootstrap-issuer",
              "aidash.run/workload-issuer": "app", "aidash.run/metadata-server": "allowed"}
    spec = template["spec"]
    spec["serviceAccountName"] = "app-aidash-server"
    spec["restartPolicy"] = "Never"
    spec.pop("affinity", None)
    spec.pop("initContainers", None)
    container = next(item for item in spec["containers"] if item["name"] == "aidash")
    container["args"] = ["serve", "--issuer-only"]
    for probe in ("startupProbe", "readinessProbe", "livenessProbe"):
        container.pop(probe, None)
    container["readinessProbe"] = {"httpGet": {"path": "/ready", "port": 8081}, "periodSeconds": 5}
    spec["containers"] = [container]
    cluster.create({"apiVersion": "batch/v1", "kind": "Job",
                    "metadata": {"name": BOOTSTRAP_ISSUER, "namespace": namespace, "labels": labels},
                    "spec": {"activeDeadlineSeconds": 3600, "backoffLimit": 0,
                             "template": {"metadata": {"labels": labels}, "spec": spec}}})


def deploy(cluster, identity, output, release, sha, settings, demo_people=None, fork=False):
    """Install both releases with writers and edge stopped, start NATS and Runner, then migrate."""
    namespace = namespace_of(identity)
    cluster.upgrade(namespace, "app", APP_CHART, app_values(cluster, identity, output, release, sha, settings))
    env_chart_values = env_values(identity, output, release, settings)
    env_chart_values["edge"]["replicas"] = 0
    cluster.upgrade(namespace, "env", ENV_CHART, env_chart_values)
    start_bootstrap_issuer(cluster, identity)
    runner_replicas = 2 if identity == PRODUCTION else 1
    cluster.scale(namespace, NATS, nats_replicas(identity))
    cluster.rollout(namespace, NATS)
    stop_egress(cluster, namespace)
    # Apply migrations (including execution/0347_runner_journal_schema) before
    # scaling and waiting on the database-backed Runner deployment.
    migrate(cluster, identity, sha, demo_people, fork, output=output)
    cluster.scale(namespace, RUNNER, runner_replicas)
    cluster.rollout(namespace, RUNNER)
    memory_schedules(cluster, identity, False)


def migrate(cluster, identity, sha, demo_people=None, fork=False, output=None):
    """One-shot stateless Job copied from the server template using the migration identity."""
    namespace = namespace_of(identity)
    demo = identity != PRODUCTION
    people = demo_people if demo and not fork else None
    template = deepcopy(cluster.get("deployment", "app-aidash-server", namespace)["spec"]["template"])
    spec = template["spec"]
    spec["serviceAccountName"] = "app-aidash-migration"
    spec["automountServiceAccountToken"] = False
    container = next(item for item in spec["containers"] if item["name"] == "aidash")
    for key in ("startupProbe", "readinessProbe", "livenessProbe", "ports"):
        container.pop(key, None)
    container.pop("args", None)
    # Switch expected role to aidash_owner (and IAM user when Cloud SQL is configured).
    cloudsql = (output or {}).get("cloudsql") or {}
    env = [
        item for item in container.get("env", [])
        if item["name"] not in {"AIDASH_EXPECTED_DATABASE_ROLE", "DATABASE_URL"}
    ]
    if cloudsql:
        owner_user = cloudsql["iam_users"]["owner"].replace("@", "%40")
        db_url = f"postgres://{owner_user}@{cloudsql['private_ip']}:5432/{cloudsql['database_name']}?sslmode=require"
        env.append({"name": "DATABASE_URL", "value": db_url})
    else:
        existing_db = next((item["value"] for item in container.get("env", []) if item["name"] == "DATABASE_URL"), None)
        if existing_db:
            env.append({"name": "DATABASE_URL", "value": existing_db.replace("aidash_server@", "aidash_owner@")})
    env.append({"name": "AIDASH_EXPECTED_DATABASE_ROLE", "value": OWNER_ROLE})
    container["env"] = env
    container["command"] = ["/bin/sh", "-ec"]
    if cloudsql:
        supported_role_keys = (
            "owner",
            "server",
            "worker",
            "egress",
            "preview",
            "runner",
            "memory_recovery",
            "memoryRecovery",
            "memoryRecoveryPrune",
        )
        role_maps = " ".join(
            f"--iam-role-map {role_key}={iam_user}"
            for role_key, iam_user in sorted(cloudsql["iam_users"].items())
            if role_key in supported_role_keys
        )
        # The migration IAM user holds `cloudsqlsuperuser` via
        # `modules/environment/cloudsql.tf`, so `setup-roles` can bootstrap
        # `aidash_*` roles, default privileges, and extensions before `migrate`.
        container["args"] = [
            f"aidash setup-roles --superuser-url \"$DATABASE_URL\" {role_maps} "
            "&& aidash migrate && aidash memory-recovery init-if-missing && aidash activation-provision"
        ]
    else:
        container["args"] = [
            "aidash migrate && aidash memory-recovery init-if-missing && aidash activation-provision"
        ]
    if demo:
        container["args"][0] += f" && aidash demo-data --from {DEMO_STRUCTURE}"
        if people is not None:
            container["args"][0] += f" --people {DEMO_PEOPLE_DIR}/people.json"
            spec.setdefault("volumes", []).append({"name": "demo-data", "secret": {"secretName": DEMO_SECRET}})
            container.setdefault("volumeMounts", []).append(
                {"name": "demo-data", "mountPath": DEMO_PEOPLE_DIR, "readOnly": True},
            )
    spec["restartPolicy"] = "Never"
    labels = {
        "app.kubernetes.io/instance": "app",
        "app.kubernetes.io/component": "migration",
        "aidash.run/metadata-server": "allowed",
    }
    wait_until(
        lambda: not live_pods(cluster, namespace, MIGRATION) and all(
            job.get("status", {}).get("succeeded") or job.get("status", {}).get("failed")
            for job in cluster.items("job", namespace, MIGRATION)
        ),
        "A previous migration Job is still running; refusing to start another",
        960,
    )
    name = f"migrate-{sha[:12]}-{secrets.token_hex(3)}"
    if demo:
        drop_demo_people(cluster, namespace)
        if people is not None:
            cluster.apply(secret(namespace, DEMO_SECRET, {"people.json": people}, environment=False))
    try:
        cluster.create({
            "apiVersion": "batch/v1", "kind": "Job",
            "metadata": {"name": name, "namespace": namespace, "labels": labels},
            "spec": {
                "backoffLimit": 0,
                "activeDeadlineSeconds": 900,
                "ttlSecondsAfterFinished": 3600,
                "template": {
                    "metadata": {"labels": labels},
                    "spec": spec,
                },
            },
        })
        if not wait_job(cluster, namespace, name, 900):
            raise RuntimeError("Migration Job failed; the database was not replaced")
    finally:
        if demo:
            drop_demo_people(cluster, namespace)


def drop_demo_people(cluster, namespace):
    if cluster.get("secret", DEMO_SECRET, namespace) is not None:
        cluster.delete("secret", DEMO_SECRET, namespace)


# A table owned by another role predates the owner and server roles: the
# migration Job could not change it and the server could not read it.
LEGACY_OWNERSHIP_SQL = (
    "SELECT EXISTS (SELECT 1 FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace"
    " WHERE n.nspname = 'public' AND c.relkind IN ('r', 'p')"
    f" AND NOT EXISTS (SELECT 1 FROM pg_roles r WHERE r.oid = c.relowner AND r.rolname = '{OWNER_ROLE}')"
    " AND NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid = 'pg_class'::regclass"
    " AND d.objid = c.oid AND d.deptype = 'e'));"
)


def reload(cluster, identity, output, settings):
    """Apply new settings to the deployed release without changing its images."""
    namespace = namespace_of(identity)
    values = cluster.values(namespace, "app")
    values.setdefault("deployment", {})["settings"] = deployment_settings(
        cluster, identity, settings.get("deployment", {"offering": "cloud"}),
    )
    values.update(
        providerCredentials={"settings": settings["provider"]},
        gcip={"settings": settings["gcip"]},
        commonAuth={"existingSecret": settings.get("common_auth", "")},
    )
    values.setdefault("execution", {})["installerNamespace"] = namespaces(identity)[3]
    values["execution"]["egress"] = egress(identity, settings["provider"], output)
    for role in ("server", "worker"):
        values.setdefault(role, {})["replicas"] = 0
    cluster.upgrade(namespace, "app", APP_CHART, values)
    start_bootstrap_issuer(cluster, identity)
    stop_egress(cluster, namespace)
    runner_replicas = 2 if identity == PRODUCTION else 1
    cluster.scale(namespace, RUNNER, runner_replicas)
    cluster.rollout(namespace, RUNNER)
    start_writers(cluster, identity)
    memory_schedules(cluster, identity, False)


def health(cluster, identity):
    """Return the authorized source of a completely rolled-out server."""
    namespace = namespace_of(identity)
    for workload in (SERVER, WORKER, RUNNER):
        cluster.rollout(namespace, workload)
    for workload in egress_workloads(cluster, namespace):
        cluster.rollout(namespace, workload)
    value = cluster.get("deployment", "app-aidash-server", namespace) or {}
    status = value.get("status", {})
    if not status.get("readyReplicas"):
        raise RuntimeError("Application server is not ready")
    return value.get("metadata", {}).get("annotations", {}).get("aidash.run/source-sha")


def address(cluster, identity):
    namespace = namespace_of(identity)
    found = []

    def assigned():
        service = cluster.get("service", LOAD_BALANCER, namespace) or {}
        ingress = service.get("status", {}).get("loadBalancer", {}).get("ingress") or []
        found[:] = [item["ip"] for item in ingress if item.get("ip")]
        return bool(found)

    wait_until(assigned, "Edge LoadBalancer has no address", 600, 10)
    if not re.fullmatch(r"(?:[0-9]{1,3}\.){3}[0-9]{1,3}", found[0]):
        raise Refused("Edge LoadBalancer address is not IPv4")
    return found[0]


def stop(cluster, identity):
    """Stop every stateless workload on explicit stop; Cloud SQL and GCS buckets stay."""
    namespace = namespace_of(identity)
    if cluster.get("namespace", namespace) is None:
        return
    delete_bootstrap_issuer(cluster, identity)
    memory_schedules(cluster, identity, True)
    stop_egress(cluster, namespace)
    for workload in (SERVER, WORKER, RUNNER, EDGE, NATS):
        if exists(cluster, namespace, workload):
            cluster.scale(namespace, workload, 0)
    cluster.delete("service", LOAD_BALANCER, namespace)
    wait_until(lambda: not live_pods(cluster, namespace), "Environment Pods did not stop", 600)


def destroy(cluster, identity):
    """Uninstall Helm releases and delete Environment namespaces (zero retained GKE PVs)."""
    names = namespaces(identity)
    for release in ("app", "env"):
        cluster.uninstall(names[0], release)
    for namespace in names:
        cluster.delete("namespace", namespace)


def memory_role_sql(database=DATABASE):
    """Read-only maintenance login, with column grants solely for FOR SHARE."""
    return f"""
DO $$ BEGIN IF NOT EXISTS (SELECT FROM pg_roles WHERE rolname = '{MEMORY_ROLE}')
 THEN CREATE ROLE {MEMORY_ROLE}; END IF; END $$;
ALTER ROLE {MEMORY_ROLE} WITH LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS NOINHERIT PASSWORD NULL;
GRANT CONNECT ON DATABASE {database} TO {MEMORY_ROLE};
GRANT USAGE ON SCHEMA public TO {MEMORY_ROLE};
GRANT SELECT ON ALL TABLES IN SCHEMA public TO {MEMORY_ROLE};
CREATE OR REPLACE FUNCTION public.aidash_memory_job_read_only() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
 IF current_user = '{MEMORY_ROLE}' THEN RAISE EXCEPTION 'memory recovery Jobs are read only' USING ERRCODE = '25006'; END IF;
 IF TG_OP = 'DELETE' THEN RETURN OLD; END IF;
 RETURN NEW;
END $$;
DO $$ DECLARE item record; BEGIN
 FOR item IN
  SELECT c.relname, a.attname FROM pg_class c
  JOIN pg_namespace n ON n.oid = c.relnamespace
  JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum = (
    SELECT min(first.attnum) FROM pg_attribute first WHERE first.attrelid = c.oid AND first.attnum > 0 AND NOT first.attisdropped)
  WHERE n.nspname = 'public' AND c.relkind IN ('r', 'p')
   AND NOT EXISTS (SELECT 1 FROM pg_depend d WHERE d.classid = 'pg_class'::regclass AND d.objid = c.oid AND d.deptype = 'e')
 LOOP
  EXECUTE format('GRANT UPDATE (%I) ON TABLE public.%I TO {MEMORY_ROLE}', item.attname, item.relname);
  EXECUTE format('DROP TRIGGER IF EXISTS aidash_memory_job_read_only ON public.%I', item.relname);
  EXECUTE format('CREATE TRIGGER aidash_memory_job_read_only BEFORE INSERT OR UPDATE OR DELETE ON public.%I FOR EACH ROW EXECUTE FUNCTION public.aidash_memory_job_read_only()', item.relname);
 END LOOP;
END $$;
"""
