# SPDX-FileCopyrightText: 2026 kent8192
# SPDX-License-Identifier: BUSL-1.1
# See enterprise/LICENSE.

"""In-memory stand-in for kube.Cluster: one method per kubectl/helm/gcloud command."""

import base64
from copy import deepcopy

from cloud import bounded_timeout

PROJECT = "aidash-fixture"
WORKLOAD_ROOT = {
    "kms_version": "projects/fixture/locations/us/keyRings/workload/cryptoKeys/root/cryptoKeyVersions/1",
    "certificate_pem": "fixture-public-root",
}
KINDS = {
    "persistentvolume": "pv",
    "persistentvolumes": "pv",
    "persistentvolumeclaim": "pvc",
    "persistentvolumeclaims": "pvc",
    "deployment": "deployment",
    "statefulset": "statefulset",
    "cronjob": "cronjob",
    "configmap": "configmap",
    "secret": "secret",
    "namespace": "namespace",
    "service": "service",
    "job": "job",
    "storageclass": "storageclass",
    "pods": "pod",
    "volumeattachments": "volumeattachment",
    "protectedapplication": "protectedapplication",
}
SHORT = {
    "app-aidash-server": "server",
    "app-aidash-worker": "worker",
    "app-execution-runner": "runner",
    "env-environment-edge": "edge",
    "env-environment-nats": "nats",
}
SELECTORS = {
    "app.kubernetes.io/instance=app,app.kubernetes.io/component in (server,worker)": {
        "app-aidash-server",
        "app-aidash-worker",
    },
    "aidash.run/runner=app": {"app-execution-runner"},
    "aidash.run/edge=env": {"env-environment-edge"},
    # Migration Pods belong to Jobs, never to a Deployment; tests model an
    # in-flight predecessor through its Job status.
    "app.kubernetes.io/instance=app,app.kubernetes.io/component=migration": set(),
}


def identity(namespace):
    return namespace[len("aidash-"):] if namespace and namespace.startswith("aidash-") else namespace


def merge(target, patch):
    for key, value in patch.items():
        if value is None:
            target.pop(key, None)
        elif isinstance(value, dict) and isinstance(target.get(key), dict):
            merge(target[key], value)
        else:
            target[key] = deepcopy(value)


class FakeCluster:
    def __init__(self, calls, now=10000):
        self.calls = calls
        self.now = now
        self.project = PROJECT
        self.pod_cidr = "10.44.0.0/14"
        self.zones = ["us-central1-a", "us-central1-b"]
        self.objects = {}
        self.releases = {}
        self.failures = {}
        self.addresses = 0
        self.crashing = set()

    # Fixture controls
    def fail(self, event, error):
        self.failures[event] = error

    def record(self, *event):
        bounded_timeout(1)  # Like cloud.run: no command starts after the deadline.
        self.calls.append(event)
        if event in self.failures:
            raise self.failures[event]

    def key(self, kind, name, namespace=None):
        kind = KINDS[kind.lower()]
        scoped = kind not in {"pv", "namespace", "storageclass", "volumeattachment"}
        return kind, namespace if scoped else None, name

    def put(self, obj):
        kind = obj["kind"].lower()
        metadata = obj.setdefault("metadata", {})
        self.objects[self.key(kind, metadata["name"], metadata.get("namespace"))] = obj
        return obj

    def workload(self, kind, namespace, name, replicas, **extra):
        current = self.objects.get(self.key(kind, name, namespace))
        obj = current or {"kind": kind.capitalize(), "metadata": {"name": name, "namespace": namespace}, "spec": {}}
        obj["spec"]["replicas"] = replicas
        merge(obj, extra)
        self.put(obj)
        return obj

    # Cluster interface
    def get(self, kind, name, namespace=None):
        bounded_timeout(1)
        key = self.key(kind, name, namespace)
        if key[0] in {"deployment", "statefulset"} and key in self.objects:
            obj = deepcopy(self.objects[key])
            obj["status"] = {"readyReplicas": obj["spec"]["replicas"]}
            return obj
        return deepcopy(self.objects.get(key))

    def items(self, kind, namespace=None, selector=None):
        bounded_timeout(1)
        kind = KINDS[kind.lower()]
        if selector == "app.kubernetes.io/instance=app,app.kubernetes.io/component=egress":
            deployments = [
                obj for (other, scope, _), obj in self.objects.items()
                if other == "deployment" and scope == namespace
                and obj["metadata"].get("labels", {}).get("app.kubernetes.io/component") == "egress"
                and obj["metadata"].get("labels", {}).get("app.kubernetes.io/instance") == "app"
            ]
            if kind == "deployment":
                return deepcopy(deployments)
            return [{"status": {"phase": "Running"}} for obj in deployments for _ in range(obj["spec"]["replicas"])]
        if kind == "pod":
            names = SELECTORS.get(selector)
            pods = []
            for (other, scope, name), obj in self.objects.items():
                if other in {"deployment", "statefulset"} and scope == namespace and (names is None or name in names):
                    state = {"waiting": {"reason": "CrashLoopBackOff"}} if name in self.crashing else {"running": {}}
                    pods += [{"status": {"phase": "Running", "containerStatuses": [{"state": state}]}}] * obj["spec"]["replicas"]
            return pods
        if kind == "job" and selector:
            labels = dict(item.split("=", 1) for item in selector.split(","))
            return [
                deepcopy(obj) for (other, scope, _), obj in self.objects.items()
                if other == kind and scope == namespace
                and labels.items() <= obj["metadata"].get("labels", {}).items()
            ]
        return [deepcopy(obj) for (other, scope, _), obj in self.objects.items() if other == kind and scope == namespace]

    def apply(self, manifest):
        if manifest["kind"] == "ProtectedApplication":
            self.record("protect", identity(manifest["metadata"]["namespace"]))
            manifest = deepcopy(manifest)
            manifest["status"] = {"readyToBackup": True}
        bounded_timeout(1)
        self.put(deepcopy(manifest))

    def create(self, manifest):
        manifest = deepcopy(manifest)
        metadata = manifest["metadata"]
        key = self.key(manifest["kind"], metadata["name"], metadata.get("namespace"))
        if key in self.objects:
            raise RuntimeError("kubectl failed (exit 1); no private command output was logged")
        if manifest["kind"] == "Job" and metadata["name"] != "app-bootstrap-issuer":
            self.record("migrate", identity(metadata["namespace"]))
            manifest["status"] = {"succeeded": 1}
        else:
            bounded_timeout(1)
        self.put(manifest)

    def delete(self, kind, name, namespace=None, timeout=600):
        key = self.key(kind, name, namespace)
        if key[0] == "job":
            bounded_timeout(1)
            self.objects.pop(key, None)
            return
        if key[0] == "namespace":
            self.record("delete_namespace", name)
            for other in [item for item in self.objects if item[1] == name]:
                del self.objects[other]
        elif key[0] == "service":
            self.record("delete_lb", identity(namespace))
        else:
            self.record("delete", key[0], identity(namespace) if namespace else name, name)
        self.objects.pop(key, None)

    def patch(self, kind, name, body, namespace=None):
        key = self.key(kind, name, namespace)
        if key[0] == "cronjob":
            self.record("suspend", identity(namespace), body["spec"]["suspend"])
        else:
            bounded_timeout(1)
        if key not in self.objects:
            raise RuntimeError("kubectl failed (exit 1); no private command output was logged")
        merge(self.objects[key], body)

    def scale(self, namespace, target, replicas):
        kind, name = target.split("/", 1)
        self.record("scale", identity(namespace), SHORT.get(name, name), replicas)
        key = self.key(kind, name, namespace)
        if key not in self.objects:
            raise RuntimeError("kubectl failed (exit 1); no private command output was logged")
        self.objects[key]["spec"]["replicas"] = replicas

    def rollout(self, namespace, target, timeout=600):
        bounded_timeout(1)
        kind, name = target.split("/", 1)
        if self.key(kind, name, namespace) not in self.objects:
            raise RuntimeError("kubectl failed (exit 1); no private command output was logged")

    def upgrade(self, namespace, release, chart, values):
        self.record("helm", identity(namespace), release)
        self.releases[(namespace, release)] = deepcopy(values)
        if release == "env":
            self.workload("deployment", namespace, "env-environment-nats", values["nats"].get("replicas", 1))
            self.workload("deployment", namespace, "env-environment-edge", values["edge"].get("replicas", 1))
            if self.key("service", "env-environment-edge", namespace) not in self.objects:
                self.addresses += 1
                self.put({
                    "kind": "Service",
                    "metadata": {"name": "env-environment-edge", "namespace": namespace},
                    "status": {"loadBalancer": {"ingress": [{"ip": f"203.0.113.{self.addresses}"}]}},
                })
        else:
            annotations = {"aidash.run/source-sha": values["release"]["sourceSha"]}
            template = {"spec": {"containers": [{
                "name": "aidash",
                "args": ["server"],
                "ports": [{"containerPort": 8080}],
                "readinessProbe": {},
                "envFrom": [{"secretRef": {"name": "app-runtime"}}],
            }]}}
            for role in ("server", "worker"):
                self.workload(
                    "deployment", namespace, "app-aidash-" + role, values[role]["replicas"],
                    metadata={"annotations": annotations}, spec={"template": template},
                )
            runner_replicas = values.get("execution", {}).get("runner", {}).get("replicas", 1)
            self.workload("deployment", namespace, "app-execution-runner", runner_replicas)
            execution = values["execution"]
            for name in (execution["sandboxNamespace"], execution["trustedNamespace"], execution["installerNamespace"]):
                self.put({"kind": "Namespace", "metadata": {"name": name}})

    def uninstall(self, namespace, release):
        self.record("uninstall", identity(namespace), release)
        self.releases.pop((namespace, release), None)

    def values(self, namespace, release):
        bounded_timeout(1)
        return deepcopy(self.releases[(namespace, release)])

    # Assertions
    def secret(self, namespace, name):
        value = self.objects[self.key("secret", name, namespace)]
        return {key: base64.b64decode(data).decode() for key, data in value["data"].items()}

    def replicas(self, namespace, kind, name):
        return self.objects[self.key(kind, name, namespace)]["spec"]["replicas"]
