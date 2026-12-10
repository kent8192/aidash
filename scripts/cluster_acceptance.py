#!/usr/bin/env python3
"""Exercise real Kubernetes pods in a new, disposable namespace.

Requires an explicit kubeconfig. Creates only task-owned namespaced resources;
never changes the user's current context or touches an existing namespace.
"""
import argparse
import json
import os
import pathlib
import socket
import subprocess
import threading
import time
import uuid

from golden_path import (
    ROOT, api_request, approve, approve_fixture_external_requests, completed_run, default_node, latest_task_run,
    approve_fixture_tool_calls, completion_messages, entity, reconcile_uncertain_http, tenant_subject,
    tool_binding, tool_descriptor, wait_for,
)
from administrator_fixture import administrator_command, administrator_identity, token_from_output
from cluster_runtime import fixture_runtime

# The PostgreSQL image's init script creates both logins from these passwords.
OWNER_PASSWORD = "acceptance-owner-password"
SERVER_PASSWORD = "acceptance-server-password"


def configure_research(base, node, fixture_url, issue, administrator_token):
    """Register and approve the research closure as its Tenant's subject.

    `issue(tenant, subject)` mints the Tenant's first Subject Credential from the host (#484).
    """
    tenant, subject = tenant_subject(base, "Cluster acceptance", "alice", issue, agents=(
        "coordinator@1.0.0", "researcher@1.0.0",
    ), administrator_token=administrator_token)
    token = subject["token"]
    tool = entity("tool", "research-http", tool_descriptor(node, {
        "transport": "http", "endpoint": fixture_url + "/research", "replay": "unsafe",
    }))
    tool["schema"] = {"type": "object", "required": ["topic"], "properties": {"topic": {"type": "string"}}, "additionalProperties": False}
    entries = [
        entity("model", "fixture-model", {"provider": "openai_compatible", "model_id": "protocol-fixture", "endpoint": fixture_url + "/v1", "context_window": 256000, "provider_max_output_tokens": 4096, "modalities": ["text"], "cost": {"currency": "USD", "input_per_million": 0}}),
        tool,
        # The coordinator's inherited lease must include its child's tool (#401).
        entity("agent", "coordinator", {"model": {"id": "fixture-model", "version": "1.0.0"}, "instructions": "Discover, delegate and synthesize.", "bindings": [tool_binding(node, "research-http")], "remove_default": [], "max_steps": 128}, capability="task.coordinate"),
        entity("cluster", "research-cluster", {"coordinator": {"id": "coordinator", "version": "1.0.0"}}),
        entity("agent", "researcher", {"model": {"id": "fixture-model", "version": "1.0.0"}, "instructions": "Research and publish findings.", "bindings": [tool_binding(node, "research-http")], "remove_default": [], "max_steps": 128}),
    ]
    for entry in entries:
        api_request(base, "/api/registry", entry, token=token)
    approve(base, tenant, token, entries)
    return token, default_node(base, tenant, token)[1]


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--kubeconfig", required=True)
    parser.add_argument("--image", default="aidash:orchestration-local")
    parser.add_argument("--frontend-image", default="aidash-frontend:orchestration-local")
    parser.add_argument("--postgres-image", default="aidash-postgres:17-pg-jsonschema-0.3.4")
    parser.add_argument("--distribution", choices=["kubernetes"], required=True)
    parser.add_argument("--keep", action="store_true")
    parser.add_argument("--dashboard", action="store_true")
    args = parser.parse_args()
    namespace = "aidash-ops-" + uuid.uuid4().hex[:10]
    report_dir = ROOT / "private" / "platform" / namespace
    report_dir.mkdir(parents=True)
    env = {**os.environ, "KUBECONFIG": str(pathlib.Path(args.kubeconfig).resolve())}
    forwards = []
    logs = []
    approval_stop = threading.Event()
    approval_thread = None
    approval_errors = []

    def kube(*command, value=None):
        result = subprocess.run(["kubectl", "--namespace", namespace, *command], input=json.dumps(value) if value is not None else None, text=True, capture_output=True, env=env, check=True)
        return result.stdout

    def apply(value):
        kube("apply", "-f", "-", value=value)

    def migrate(node):
        """Apply the native history as the owner before the node's release starts;
        its servers and workers log in as aidash_server and never migrate (#262)."""
        name = f"aidash-{node}-migrate"
        apply({"apiVersion": "batch/v1", "kind": "Job", "metadata": {"name": name}, "spec": {"backoffLimit": 0, "template": {"spec": {"restartPolicy": "Never", "automountServiceAccountToken": False, "containers": [{"name": "migrate", "image": args.image, "imagePullPolicy": "IfNotPresent", "args": ["migrate"], "envFrom": [{"secretRef": {"name": f"aidash-{node}"}}], "env": [{"name": "DATABASE_URL", "value": f"postgres://aidash_owner:{OWNER_PASSWORD}@postgres:5432/aidash_{node}"}, {"name": "AIDASH_DEPLOYMENT_ID", "value": f"aidash://ops-{node}"}]}]}}}})
        try:
            kube("wait", "--for=condition=complete", f"job/{name}", "--timeout=600s")
        finally:
            result = subprocess.run(["kubectl", "--namespace", namespace, "logs", f"job/{name}"], text=True, capture_output=True, env=env)
            (report_dir / f"{name}.log").write_text(result.stdout + result.stderr)

    def service(name, port):
        return {"apiVersion": "v1", "kind": "Service", "metadata": {"name": name}, "spec": {"selector": {"app": name}, "ports": [{"port": port, "targetPort": port}]}}

    def stateful(name, image, port, container, mount, size="1Gi"):
        container = {"name": name, "image": image, "ports": [{"containerPort": port}], "resources": {"requests": {"cpu": "100m", "memory": "128Mi"}, "limits": {"cpu": "2", "memory": "1Gi"}}, "volumeMounts": [{"name": "data", "mountPath": mount}], **container}
        return {"apiVersion": "apps/v1", "kind": "StatefulSet", "metadata": {"name": name}, "spec": {"serviceName": name, "replicas": 1, "selector": {"matchLabels": {"app": name}}, "template": {"metadata": {"labels": {"app": name}}, "spec": {"automountServiceAccountToken": False, "containers": [container]}}, "volumeClaimTemplates": [{"metadata": {"name": "data"}, "spec": {"accessModes": ["ReadWriteOnce"], "resources": {"requests": {"storage": size}}}}]}}

    def forward(name, remote):
        with socket.socket() as listener:
            listener.bind(("127.0.0.1", 0))
            port = listener.getsockname()[1]
        log = open(report_dir / f"forward-{name}.log", "w")
        logs.append(log)
        proc = subprocess.Popen(["kubectl", "-n", namespace, "port-forward", f"service/{name}", f"{port}:{remote}"], stdout=log, stderr=log, env=env)
        forwards.append(proc)
        return f"http://127.0.0.1:{port}"

    def rollout(name):
        kube("rollout", "status", f"deployment/{name}", "--timeout=180s")

    created = False
    try:
        kube("create", "namespace", namespace)
        created = True
        print(f"Created {args.distribution} acceptance namespace {namespace}", flush=True)
        apply({"apiVersion": "v1", "kind": "ConfigMap", "metadata": {"name": "fixture-code"}, "data": {name: (ROOT / "scripts" / name).read_text() for name in ["golden_path.py", "tool_call_approvals.py", "oidc_fixture.py", "cluster_fixture.py", "administrator_fixture.py"]}})
        database = stateful("postgres", args.postgres_image, 5432, {"args": ["-c", "max_connections=400"], "env": [{"name": "POSTGRES_USER", "value": "aidash"}, {"name": "POSTGRES_PASSWORD", "value": "acceptance-local-password"}, {"name": "POSTGRES_DB", "value": "aidash_a"}, {"name": "AIDASH_OWNER_PASSWORD", "value": OWNER_PASSWORD}, {"name": "AIDASH_SERVER_PASSWORD", "value": SERVER_PASSWORD}], "readinessProbe": {"exec": {"command": ["pg_isready", "-h", "127.0.0.1", "-U", "aidash", "-d", "aidash_a"]}, "periodSeconds": 2}}, "/var/lib/postgresql/data")
        nats = stateful("nats", "nats:2.12-alpine", 4222, {"args": ["-js", "-sd", "/data"], "readinessProbe": {"tcpSocket": {"port": 4222}, "periodSeconds": 2}}, "/data")
        fixture = {"apiVersion": "apps/v1", "kind": "Deployment", "metadata": {"name": "fixture"}, "spec": {"replicas": 1, "selector": {"matchLabels": {"app": "fixture"}}, "template": {"metadata": {"labels": {"app": "fixture"}}, "spec": {"automountServiceAccountToken": False, "containers": [{"name": "fixture", "image": "python:3.13-alpine", "command": ["python3", "/scripts/cluster_fixture.py"], "ports": [{"containerPort": 8000}], "volumeMounts": [{"name": "code", "mountPath": "/scripts", "readOnly": True}], "readinessProbe": {"httpGet": {"path": "/status", "port": 8000}}, "resources": {"requests": {"cpu": "50m", "memory": "64Mi"}, "limits": {"cpu": "1", "memory": "256Mi"}}}], "volumes": [{"name": "code", "configMap": {"name": "fixture-code"}}]}}}}
        apply({"apiVersion": "v1", "kind": "List", "items": [database, nats, fixture, service("postgres", 5432), service("nats", 4222), service("fixture", 8000)]})
        kube("rollout", "status", "statefulset/postgres", "--timeout=180s")
        for node in ["a", "b"]:
            apply({"apiVersion": "v1", "kind": "Secret", "metadata": {"name": f"aidash-{node}"}, "stringData": {"DATABASE_URL": f"postgres://aidash_server:{SERVER_PASSWORD}@postgres:5432/aidash_{node}", "NATS_URL": "nats://nats:4222", "REINHARDT_SECRET_KEY": uuid.uuid4().hex + uuid.uuid4().hex}})
            migrate(node)
            repo, tag = args.image.rsplit(":", 1)
            frontend_repo, frontend_tag = args.frontend_image.rsplit(":", 1)
            subprocess.run(["helm", "upgrade", "--install", f"ops-{node}", str(ROOT / "deploy/helm/aidash"), "--namespace", namespace, "--set", f"deployment.id=aidash://ops-{node}", "--set", f"existingSecret=aidash-{node}", "--set", f"image.repository={repo}", "--set", f"image.tag={tag}", "--set", f"frontend.image.repository={frontend_repo}", "--set", f"frontend.image.tag={frontend_tag}", "--set-json", 'keylessEndpoints={"permittedPrivateOrigins":["http://fixture:8000"]}', "--wait", "--timeout", "5m"], check=True, env=env, stdout=subprocess.DEVNULL)
            runtime = fixture_runtime(apply, f"ops-{node}-fixture")
            for role in ("server", "worker"):
                name = f"ops-{node}-aidash-{role}"
                kube("patch", "deployment", name, "--type=strategic", "-p", json.dumps({"spec": {"template": {"spec": runtime}}}))
                rollout(name)
        for service_name in ["nats"]:
            kube("rollout", "status", f"statefulset/{service_name}", "--timeout=180s")
        # The fixture provisions activation once; runtime bootstrapping stays off.
        activation_scopes = {}
        for node in ["a", "b"]:
            activation_scopes[node] = json.loads(kube("exec", f"deployment/ops-{node}-aidash-server", "--", "aidash", "activation-provision"))
            wait_for(lambda node=node: "activation transport ready" in kube("logs", f"deployment/ops-{node}-aidash-worker"), timeout=30, label="activation consumer ready")
        rollout("fixture")
        fixture_url = forward("fixture", 8000)
        bases = [forward(f"ops-{node}-aidash", 8080) for node in ["a", "b"]]
        for base in bases:
            wait_for(lambda base=base: api_request(base, "/health"), label="cluster server")
        base_a = bases[0]
        # Research stays on Node A, as in golden_path.py. Scoped Golden Path
        # exercises the grant/admission protocol for execution across Nodes.
        def issue_credential(tenant, subject):
            # A Deployment Administrator holds no Tenant authority (#484): the host command issues the first credential.
            return json.loads(kube("exec", "deployment/ops-a-aidash-server", "--", "manage", "issue-subject-credential",
                                   "--tenant", tenant, "--subject", subject, "--label", "acceptance_host", "--expires-in-seconds", "3600").strip().splitlines()[-1])

        identity = administrator_identity(lambda sql: kube(
            "exec", "postgres-0", "--", "psql", "-U", "aidash", "-d", "aidash_a",
            "-v", "ON_ERROR_STOP=1", "-c", sql))
        admin_token = token_from_output(kube(
            "exec", "deployment/ops-a-aidash-server", "--", "manage", *administrator_command(identity)))
        token, address = configure_research(base_a, "aidash://ops-a", "http://fixture:8000", issue_credential, admin_token)
        discovered = api_request(base_a, "/api/discover", {"capability": "web.search", "language": "ja"}, token=token)
        assert {a["node_id"] for a in discovered["agents"]} == {address}

        def approve_calls():
            while not approval_stop.wait(2):
                try:
                    approve_fixture_external_requests(base_a, token)
                    approve_fixture_tool_calls(base_a, token)
                except OSError as error:
                    print(f"--- approval poll unavailable: {error!r}", flush=True)
                except Exception as error:
                    approval_errors.append(str(error))
                    return

        approval_thread = threading.Thread(target=approve_calls, daemon=True)
        approval_thread.start()
        goal = api_request(base_a, "/api/threads", {"title": "Cluster recovery acceptance", "request": "Compare Rust web frameworks", "target": {"id": "research-cluster", "version": "1.0.0"}, "target_kind": "cluster"}, token=token)
        thread = goal["id"]
        # Poll the fixture independently of subject state reads: those can take
        # longer than the held HTTP result, so kill before looking up the Run.
        wait_for(lambda: api_request(fixture_url, "/status")["remote_effect_started"], timeout=300, label="Actix external effect")
        pods = json.loads(kube("get", "pods", "-l", "app.kubernetes.io/instance=ops-a,app.kubernetes.io/component=worker", "-o", "json"))["items"]
        assert len(pods) == 1
        kube("delete", "pod", pods[0]["metadata"]["name"], "--grace-period=0", "--force", "--wait=false")
        kube("scale", "deployment/ops-a-aidash-worker", "--replicas=3")
        kube("scale", "deployment/ops-a-aidash-server", "--replicas=2")
        print("Killed Node A worker after effect; scaled workers to three and servers to two", flush=True)
        tasks = api_request(base_a, f"/api/threads/{thread}", token=token)["tasks"]
        actix = next(task for task in tasks if task["title"] == "Actix")
        before = latest_task_run(base_a, actix["id"], token)
        assert before is not None, "The Actix task must have a Run"
        reconciled_key = reconcile_uncertain_http(base_a, before["id"], lambda: api_request(fixture_url, "/status")["effects"], token)

        def complete():
            value = api_request(base_a, f"/api/threads/{thread}", token=token)
            return value if len(value["tasks"]) == 4 and all(t["status"] == "COMPLETED" for t in value["tasks"]) else False

        snapshot = wait_for(complete, timeout=600, label="cluster golden path")
        recovered = wait_for(lambda: completed_run(base_a, before["id"], token), label="same research run")
        assert len(completion_messages(snapshot)) == 4
        effects = api_request(fixture_url, "/status")
        assert len(effects["effects"]) == 3
        assert effects["requests"][reconciled_key] == 1, "An uncertain Unsafe HTTP invocation must not be replayed automatically"
        assert any(e["kind"] == "execution.recovered" and e["data"].get("run_id") == recovered["id"] for e in api_request(base_a, "/api/events", token=token)["events"])
        assert not approval_errors, approval_errors
        approval_stop.set()
        approval_thread.join(timeout=5)
        for node in ["a", "b"]:
            for role in ["server", "worker"]:
                name = f"ops-{node}-aidash-{role}"
                kube("rollout", "restart", f"deployment/{name}")
                rollout(name)
        # The public Service stays stable as its backend server Pods roll.
        for node, base in zip(["a", "b"], bases):
            identity = wait_for(lambda base=base: api_request(base, "/health"), label="rolled server")
            assert identity["deployment"] == f"aidash://ops-{node}"
        after = api_request(base_a, f"/api/threads/{thread}", token=token)
        assert {t["id"] for t in after["tasks"]} == {t["id"] for t in snapshot["tasks"]}
        assert {message["id"] for message in completion_messages(after)} == {message["id"] for message in completion_messages(snapshot)}
        observation = api_request(base_a, "/api/deployment", token=admin_token)
        assert observation["enabled"] and observation["namespace"] == namespace
        assert next(d for d in observation["deployments"] if d["role"] == "worker")["ready"] == 3
        assert all(p["name"].startswith("ops-a-") for p in observation["pods"])
        if args.dashboard:
            # The Helm public Service selects frontend Pods; its port-forward is already in bases.
            subprocess.run(["node", "web/scripts/inspect-deployment.mjs"], cwd=ROOT, env={**env, "AIDASH_E2E_URL": base_a, "AIDASH_E2E_DEPLOYMENT_ADMINISTRATOR_TOKEN": admin_token}, check=True)
        kube("scale", "deployment/ops-a-aidash-worker", "--replicas=0")
        wait_for(lambda: not json.loads(kube("get", "pods", "-l", "app.kubernetes.io/instance=ops-a,app.kubernetes.io/component=worker", "-o", "json"))["items"], timeout=60, label="graceful stop")
        kube("scale", "deployment/ops-a-aidash-worker", "--replicas=1")
        rollout("ops-a-aidash-worker")
        assert len(api_request(fixture_url, "/status")["effects"]) == 3
        for node in ["a", "b"]:
            observed_scope = json.loads(kube("exec", f"deployment/ops-{node}-aidash-server", "--", "aidash", "activation-provision"))
            assert observed_scope == activation_scopes[node], "Pod replacement must retain the same durable consumer"
            server_log = kube("logs", f"deployment/ops-{node}-aidash-server", "--all-pods=true")
            assert "activation lease committed" not in server_log, "server role consumed activation"
        image_ids = sorted({c["imageID"] for pod in json.loads(kube("get", "pods", "-o", "json"))["items"] for c in pod.get("status", {}).get("containerStatuses", [])})
        report = {"distribution": args.distribution, "kubernetes": json.loads(kube("version", "-o", "json"))["serverVersion"]["gitVersion"], "namespace": namespace, "image": args.image, "frontend_image": args.frontend_image, "thread": thread, "recovered_run": recovered["id"], "tasks": 4, "completion_messages": len(completion_messages(snapshot)), "external_effects": 3, "worker_sigkill": "passed", "worker_scale_up_down": "passed", "server_scale_up": "passed", "rolling_updates": "passed", "stable_identity": "passed", "deployment_observation": observation, "base_a": bases[0], "base_b": bases[1]}
        report.update({"activation_scopes": activation_scopes, "activation_consumer_survived_replacement": True, "server_did_not_claim": True, "git_sha": subprocess.check_output(["git", "rev-parse", "HEAD"], cwd=ROOT, text=True).strip(), "dirty": bool(subprocess.check_output(["git", "status", "--porcelain"], cwd=ROOT)), "image_ids": image_ids})
        source_manifest = os.environ.get("AIDASH_CLUSTER_SOURCE_MANIFEST")
        if source_manifest:
            report["build_source"] = json.loads(pathlib.Path(source_manifest).read_text())
        (report_dir / "report.json").write_text(json.dumps(report, indent=2))
        print(f"Cluster acceptance passed: {report_dir / 'report.json'}", flush=True)
        if args.keep:
            print(f"Retained until interrupted: {bases}", flush=True)
            while True:
                time.sleep(1)
    finally:
        approval_stop.set()
        if approval_thread is not None:
            approval_thread.join(timeout=5)
        if created:
            try:
                (report_dir / "pods.json").write_text(kube("get", "pods", "-o", "json"))
                (report_dir / "events.json").write_text(kube("get", "events", "-o", "json"))
                for node in ["a", "b"]:
                    for role, workload in [("server", f"ops-{node}-aidash-server"), ("worker", f"ops-{node}-aidash-worker"), ("frontend", f"ops-{node}-frontend")]:
                        (report_dir / f"{node}-{role}.log").write_text(kube("logs", f"deployment/{workload}", "--all-pods=true", "--tail=100"))
            except subprocess.CalledProcessError:
                pass
        for process in forwards:
            process.terminate()
            process.wait(timeout=10)
        for log in logs:
            log.close()
        if created:
            kube("delete", "namespace", namespace, "--wait=false")


if __name__ == "__main__":
    main()
