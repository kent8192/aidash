#!/usr/bin/env python3
"""The golden path on real Kubernetes Pods, in a new, disposable namespace.

One Helm release runs with its own PostgreSQL and NATS. A person signs in through an OIDC issuer
and starts the Task in Chromium. KEDA starts a Worker for it, whose process and Pod are then
killed while the model still thinks. Another Pod has to continue the same Run. The server grows to
two replicas meanwhile, and both roles are replaced afterwards without changing the finished Task.

It needs an explicit kubeconfig, never changes the caller's current context and removes only the
namespace that it created. The model and the issuer are test doubles, as in `golden_path.py`.
"""
import argparse
import json
import os
import pathlib
import secrets
import subprocess
import tempfile
import time
import urllib.request
import uuid

from acceptance_stack import Person, answers, free_port, only, scripted_agent, wait_for
from cluster_fixture import PORT as MODEL_PORT
from golden_path import LEASE_SECONDS, ROOT, check_recovery, completed, delivered, published, start_in_dashboard
from oidc_fixture import BrowserSession, Issuer, generate_key, oidc_environment, relay_container

RELEASE = "ops"
DEPLOYMENT = f"aidash://{RELEASE}"
DATABASE = "aidash_workspace"
ENDED = {"completed", "failed", "retired", "stopped"}
SERVER, WORKER = f"deployment/{RELEASE}-aidash-server", f"deployment/{RELEASE}-aidash-worker"
MODEL_ORIGIN = f"http://model:{MODEL_PORT}"
PYTHON = "python:3.13-slim"
FIXTURE_FILES = ("acceptance_stack.py", "cluster_fixture.py", "golden_path.py", "oidc_fixture.py")
BLOBS = "/var/lib/aidash/acceptance-blobs"
# Kills the Worker itself. Deleting its Pod alone would let it stop in order first.
KILL_WORKER = """
import os, pathlib, signal
for process in pathlib.Path("/proc").iterdir():
    try:
        if process.name.isdigit() and (process / "comm").read_text().strip() == "aidash":
            os.kill(int(process.name), signal.SIGKILL)
            print(process.name)
    except (FileNotFoundError, ProcessLookupError):
        pass
"""


def values(frontend_image, *, execution=None, extra=None):
    """One Worker Pod holds every Slot of this Task, and KEDA looks often so that the run stays short."""
    repository, tag = frontend_image.rsplit(":", 1)
    config = {
        "deployment": {"id": DEPLOYMENT},
        "existingSecret": RELEASE + "-settings",
        "frontend": {"image": {"repository": repository, "tag": tag}},
        "worker": {"autoscaling": {"enabled": True, "pollingInterval": 5, "cooldownPeriod": 30, "maxReplicaCount": 2}},
        "keylessEndpoints": {"permittedPrivateOrigins": [MODEL_ORIGIN]},
    }
    if execution:
        config["execution"] = execution
    if extra:
        for key, val in extra.items():
            if isinstance(val, dict) and isinstance(config.get(key), dict):
                config[key] = {**config[key], **val}
            else:
                config[key] = val
    return config


def fixture_pod(name, command, port, volumes, mounts):
    return [
        {"apiVersion": "apps/v1", "kind": "Deployment", "metadata": {"name": name}, "spec": {
            "selector": {"matchLabels": {"app": name}},
            "template": {"metadata": {"labels": {"app": name}}, "spec": {
                "automountServiceAccountToken": False, "volumes": volumes,
                "containers": [{"name": name, "image": PYTHON, "command": command, "volumeMounts": mounts,
                                "ports": [{"containerPort": port}], "readinessProbe": {"tcpSocket": {"port": port}},
                                "resources": {"requests": {"cpu": "50m", "memory": "64Mi"}, "limits": {"memory": "256Mi"}}}]}}}},
        {"apiVersion": "v1", "kind": "Service", "metadata": {"name": name},
         "spec": {"selector": {"app": name}, "ports": [{"port": port}]}},
    ]


def fixtures(issuer, key, *, model_script="cluster_fixture.py", extra_files=()):
    """The model, the issuer and the volume that stands in for Object Storage."""
    code = [{"name": "code", "configMap": {"name": "fixture-code"}}]
    mount = [{"name": "code", "mountPath": "/scripts", "readOnly": True}]
    files = list(dict.fromkeys([*FIXTURE_FILES, model_script, *extra_files]))
    return [
        {"apiVersion": "v1", "kind": "ConfigMap", "metadata": {"name": "fixture-code"},
         "data": {name: (ROOT / "scripts" / name).read_text() for name in files}},
        {"apiVersion": "v1", "kind": "Secret", "metadata": {"name": "issuer-key"}, "stringData": {"key.pem": key}},
        {"apiVersion": "v1", "kind": "PersistentVolumeClaim", "metadata": {"name": "blobs"},
         "spec": {"accessModes": ["ReadWriteOnce"], "resources": {"requests": {"storage": "1Gi"}}}},
        *fixture_pod("model", ["python3", f"/scripts/{model_script}"], MODEL_PORT, code, mount),
        *fixture_pod("oidc", ["python3", "/scripts/oidc_fixture.py", "serve", "--key", "/key/key.pem",
                              "--issuer", issuer, "--port", "8000"], 8000,
                     [*code, {"name": "key", "secret": {"secretName": "issuer-key"}}],
                     [*mount, {"name": "key", "mountPath": "/key", "readOnly": True}]),
    ]


def with_fixtures(manifest, issuer_port, *, mount_blobs=True):
    """The server and the Workers share the volume, and the server reaches the issuer on its own loopback."""
    name = "deployment/" + manifest["metadata"]["name"]
    if manifest["kind"] == "Deployment" and name in (SERVER, WORKER):
        pod = manifest["spec"]["template"]["spec"]
        if mount_blobs:
            pod["volumes"].append({"name": "blobs", "persistentVolumeClaim": {"claimName": "blobs"}})
            pod["containers"][0]["volumeMounts"].append({"name": "blobs", "mountPath": BLOBS})
        if name == SERVER:
            pod["containers"].append(relay_container(issuer_port, "oidc:8000", PYTHON))
    return manifest


class Cluster:
    """A namespace of its own in the given cluster, with the port-forwards into it."""

    def __init__(self, kubeconfig):
        self.namespace = "aidash-ops-" + uuid.uuid4().hex[:10]
        self.report = ROOT / "private" / "platform" / self.namespace
        self.environment = {**os.environ, "KUBECONFIG": str(pathlib.Path(kubeconfig).resolve())}
        self.forwards = []
        self.logs = []

    def __enter__(self):
        self.report.mkdir(parents=True)
        self.kube("create", "namespace", self.namespace)
        return self

    def __exit__(self, *_):
        try:
            self.collect()
        finally:
            for process in self.forwards:
                process.terminate()
                process.wait(timeout=10)
            for log in self.logs:
                log.close()
            self.kube("delete", "namespace", self.namespace, "--wait=false")

    def kube(self, *command, value=None):
        done = subprocess.run(["kubectl", "--namespace", self.namespace, *command], env=self.environment, text=True,
                              capture_output=True, input=None if value is None else json.dumps(value), check=False)
        assert done.returncode == 0, f"kubectl {' '.join(command)[:300]} ended with {done.returncode}: {done.stderr[-2000:]}"
        return done.stdout

    def apply(self, value):
        self.kube("apply", "-f", "-", value=value)

    def pods(self, component):
        selector = f"app.kubernetes.io/instance={RELEASE},app.kubernetes.io/component={component}"
        return json.loads(self.kube("get", "pods", "-l", selector, "-o", "json"))["items"]

    def rollout(self, *names):
        for name in names:
            self.kube("rollout", "status", name, "--timeout=300s")

    def finish(self, job):
        """Wait for `job` and keep its log. A failed one says why."""
        name = "job/" + job["metadata"]["name"]
        try:
            self.kube("wait", "--for=condition=complete", name, "--timeout=600s")
        finally:
            (self.report / f"{job['metadata']['name']}.log").write_text(self.kube("logs", name, "--all-pods=true"))

    def forward(self, name, remote, port):
        """`service/name` on 127.0.0.1:`port`. The issuer and the dashboard need a port that is known beforehand."""
        log = open(self.report / f"forward-{name}.log", "w")  # noqa: SIM115 - closed by __exit__
        self.logs.append(log)
        self.forwards.append(subprocess.Popen(["kubectl", "-n", self.namespace, "port-forward", f"service/{name}", f"{port}:{remote}"],
                                              stdout=log, stderr=log, env=self.environment))
        return f"http://127.0.0.1:{port}"

    def sql(self, statement):
        """`statement` as the superuser. Use it only for what no API offers."""
        self.kube("exec", f"{RELEASE}-postgres-0", "--", "psql", "-U", "aidash", "-d", DATABASE, "-v", "ON_ERROR_STOP=1", "-c", statement)

    def idle(self):
        """KEDA removes the last Worker when no Run waits."""
        wait_for(lambda: not self.pods("worker"), timeout=600, every=2, label="no Worker Pods")
        assert json.loads(self.kube("get", WORKER, "-o", "json"))["spec"]["replicas"] == 0

    def kill_workers(self):
        """SIGKILL every Worker process and remove its Pod. Returns the names of the Pods."""
        names = [pod["metadata"]["name"] for pod in self.pods("worker") if pod["status"]["phase"] == "Running"]
        assert names, "the Task has no running Worker"
        for name in names:
            assert self.kube("exec", name, "--", "python3", "-I", "-c", KILL_WORKER).split(), f"{name} runs no Worker"
        self.kube("delete", "pod", *names, "--grace-period=0", "--force", "--wait=false")
        return names

    def collect(self):
        """Keep what explains a failure. A Pod that never started has no log."""
        for name, command in {"pods.json": ("get", "pods", "-o", "json"), "events.json": ("get", "events", "-o", "json"),
                              **{f"{name}.log": ("logs", f"deployment/{name}", "--all-pods=true", "--all-containers", "--tail=2000")
                                 for name in ("model", "oidc", f"{RELEASE}-aidash-server", f"{RELEASE}-aidash-worker", f"{RELEASE}-frontend")}}.items():
            try:
                (self.report / name).write_text(self.kube(*command))
            except AssertionError as error:
                (self.report / name).write_text(str(error))


def install(cluster, arguments, base, issuer, issuer_port, *, execution=None, extra_values=None,
            extra_settings=None, extra_manifests=None, model_script="cluster_fixture.py",
            extra_files=(), mount_blobs=True):
    """Start the fixtures and the chart. Returns the migration Job."""
    from cluster_workload_certificates import provision_root, render

    with tempfile.TemporaryDirectory() as directory:
        key = generate_key(pathlib.Path(directory) / "issuer-key.pem").read_text()
    for manifest in fixtures(issuer.issuer, key, model_script=model_script, extra_files=extra_files):
        cluster.apply(manifest)
    for manifest in (extra_manifests or ()):
        cluster.apply(manifest)
    provision_root(cluster.apply, RELEASE)
    settings = {
        "REINHARDT_SECRET_KEY": secrets.token_hex(32),
        "AIDASH_PROVIDER_STORE_MASTER_KEY": secrets.token_hex(32),
        "AIDASH_PROVIDER_FINGERPRINT_KEY": secrets.token_hex(32),
        "AIDASH_DESKTOP_ACCESS_SECONDS": "900",
        **({"AIDASH_BLOB_DIR": BLOBS} if mount_blobs else {}),
        **oidc_environment(issuer, base),
        **(extra_settings or {}),
    }
    cluster.apply({"apiVersion": "v1", "kind": "Secret", "metadata": {"name": RELEASE + "-settings"},
                   "stringData": settings})
    uid = cluster.kube("get", "namespace", cluster.namespace, "-o", "jsonpath={.metadata.uid}")
    chart_values = values(arguments.frontend_image, execution=execution, extra=extra_values)
    manifests = render(
        RELEASE, cluster.namespace, uid, arguments.image, arguments.postgres_image, DATABASE, chart_values,
        kube_version="1.37.0" if execution else None,
    )
    for manifest in manifests:
        cluster.apply(with_fixtures(manifest, issuer_port, mount_blobs=mount_blobs))
    migration = only([m for m in manifests if m["kind"] == "Job" and m["metadata"]["name"] == RELEASE + "-migrate-1"], "migration Job")
    cluster.finish(migration)
    cluster.rollout("deployment/model", "deployment/oidc", SERVER, f"deployment/{RELEASE}-frontend")
    scaler = only([m for m in manifests if m["kind"] == "ScaledObject"], "ScaledObject")["metadata"]["name"]
    cluster.kube("wait", "--for=condition=Ready", f"scaledobject/{scaler}", "--timeout=180s")
    return migration


def model_status(url, path="/status", body=None):
    with urllib.request.urlopen(urllib.request.Request(url + path, data=body), timeout=10) as response:
        status = json.load(response)
    assert not status["errors"], status["errors"]
    return status


def settled(person, path):
    """The Task once all its Runs have ended, else None. The judge's Run ends only after the Goal is met."""
    task = person.api(path)
    return task if all(run["phase"] in ENDED for run in task["runs"]) else None


def unchanged(before, now, cause):
    changed = {key: (before.get(key), now.get(key)) for key in sorted(before.keys() | now.keys()) if before.get(key) != now.get(key)}
    assert not changed, f"{cause} changed the Task: {changed}"


def replace(cluster, person, path):
    """Restart both roles while `person` keeps reading the Task. An update may not refuse one request."""
    def servers():
        return {pod["metadata"]["name"] for pod in cluster.pods("server")}

    def gone():
        for _ in range(20):
            try:
                person.api(path)
            except OSError as error:  # `wait_for` would try again.
                raise AssertionError(f"The restart broke a request: {error!r}") from error
        return not before & servers()
    before = servers()
    cluster.kube("rollout", "restart", SERVER, WORKER)
    wait_for(gone, timeout=300, label="the end of the old servers")
    cluster.rollout(SERVER, WORKER)


def journey(cluster, arguments):
    base_port, issuer_port = free_port(), free_port()
    base = f"http://127.0.0.1:{base_port}"
    issuer = Issuer(f"http://127.0.0.1:{issuer_port}/issuer")
    migration = install(cluster, arguments, base, issuer, issuer_port)
    cluster.forward("oidc", 8000, issuer_port)
    cluster.forward(f"{RELEASE}-aidash", 8080, base_port)
    model = cluster.forward("model", MODEL_PORT, free_port())
    for url in (issuer.issuer + "/.well-known/openid-configuration", base + "/health", model + "/status"):
        wait_for(lambda url=url: answers(url), label=url)

    ann = Person(BrowserSession(base, base, issuer).login("ann"))
    scripted_agent(cluster.sql, ann, MODEL_ORIGIN, "Researcher", "Compare what the Goal asks for and publish one report.")
    cluster.idle()
    task = start_in_dashboard(base, ann)
    path = f"/api/workspaces/{ann.workspace}/tasks/{task['id']}"
    wait_for(lambda: model_status(model)["holding"], timeout=300, label="a Worker from KEDA and the published report")
    author, report = published(ann, path)
    killed = cluster.kill_workers()
    model_status(model, "/interrupted", b"")
    cluster.kube("scale", SERVER, "--replicas=2")
    print(f"Killed {killed} during Run {author['id']} and scaled the server to two", flush=True)

    def ended():
        model_status(model)
        return completed(ann, path)
    after = wait_for(ended, timeout=LEASE_SECONDS + 300, every=1, label="the met Goal")
    recovered = check_recovery(ann, path, author, report, after)
    successors = [pod["metadata"]["name"] for pod in cluster.pods("worker") if pod["metadata"]["name"] not in killed]
    assert successors, "no new Worker Pod continued the Run"
    answer = only(wait_for(lambda: delivered(ann, path), label="the delivered answer"), "delivered answer")
    cluster.rollout(SERVER)
    after = wait_for(lambda: settled(ann, path), label="the end of every Run")

    replace(cluster, ann, path)
    unchanged(after, ann.api(path), "replacing the servers and the Workers")
    assert only(ann.api(f"{path}/artifacts"), "Artifact version") == report
    assert only(delivered(ann, path), "delivered answer") == answer
    cluster.idle()

    # Later upgrades run the same Job again.
    migration["metadata"]["name"] += "-again"
    cluster.apply(migration)
    cluster.finish(migration)
    unchanged(after, ann.api(path), "a repeated migration")
    subprocess.run(["node", "web/scripts/inspect-deployment.mjs"], cwd=ROOT, env={**os.environ, "AIDASH_E2E_URL": base}, check=True, timeout=180)
    return {"task": task["id"], "run": author["id"], "killed_pods": killed, "successor_pods": successors,
            "generations": [author["execution_generation"], recovered["execution_generation"]], "base": base}


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--kubeconfig", required=True)
    parser.add_argument("--image", default="aidash:cluster-acceptance")
    parser.add_argument("--frontend-image", default="aidash-frontend:cluster-acceptance")
    parser.add_argument("--postgres-image", default="aidash-postgres:17-pgvector-0.8.7")
    parser.add_argument("--keep", action="store_true", help="keep the namespace until Ctrl+C")
    arguments = parser.parse_args()
    with Cluster(arguments.kubeconfig) as cluster:
        print(f"Created namespace {cluster.namespace}; evidence is in {cluster.report}", flush=True)
        started = time.monotonic()
        report = journey(cluster, arguments)
        pods = json.loads(cluster.kube("get", "pods", "-o", "json"))["items"]
        report.update({
            "seconds": round(time.monotonic() - started),
            "kubernetes": json.loads(cluster.kube("version", "-o", "json"))["serverVersion"]["gitVersion"],
            "image_ids": sorted({status["imageID"] for pod in pods for status in pod["status"].get("containerStatuses", [])}),
        })
        if manifest := os.environ.get("AIDASH_CLUSTER_SOURCE_MANIFEST"):
            report["build_source"] = json.loads(pathlib.Path(manifest).read_text())
        (cluster.report / "report.json").write_text(json.dumps(report, indent=2))
        print(f"Cluster acceptance passed in {report['seconds']} s: {cluster.report / 'report.json'}", flush=True)
        if arguments.keep:
            print(f"Kept until interrupted: {report['base']}", flush=True)
            while True:
                time.sleep(1)


if __name__ == "__main__":
    main()
