#!/usr/bin/env python3
"""Exercise real Kubernetes pods in a new, disposable namespace.

Requires an explicit kubeconfig. Creates task-owned resources tied to its disposable namespace;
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
    ROOT, api_request, approve, approve_fixture_tool_calls,
    capture_pre_interruption_actix, completion_messages, default_node, entity, open_agent_thread,
    reconcile_uncertain_http, researcher_address, tenant_subject, tool_binding, tool_descriptor,
    verify_actix_recovery, wait_for,
)
from administrator_fixture import administrator_command, administrator_identity, token_from_output
from cluster_runtime import fixture_runtime


def configure_research(base, deployment, fixture_url, issue, administrator_token):
    """Register and approve the research closure as its Tenant's subject.

    `issue(tenant, subject)` mints the Tenant's first Subject Credential from the host (#484).
    """
    tenant, subject = tenant_subject(base, "Cluster acceptance", "alice", issue, agents=(
        "coordinator@1.0.0", "researcher@1.0.0",
    ), administrator_token=administrator_token)
    token = subject["token"]
    tool = entity("tool", "research-http", tool_descriptor(deployment, {
        "transport": "http", "endpoint": fixture_url + "/research", "replay": "unsafe",
    }))
    tool["schema"] = {"type": "object", "required": ["topic"], "properties": {"topic": {"type": "string"}}, "additionalProperties": False}
    entries = [
        entity("model", "fixture-model", {"provider": "openai_compatible", "model_id": "protocol-fixture", "endpoint": fixture_url + "/v1", "context_window": 256000, "provider_max_output_tokens": 4096, "modalities": ["text"], "cost": {"currency": "USD", "input_per_million": 0}}),
        tool,
        # The coordinator's inherited lease must include its child's tool (#401).
        entity("agent", "coordinator", {
            "model": {"id": "fixture-model", "version": "1.0.0"},
            "instructions": "Discover, delegate and synthesize.",
            "bindings": [tool_binding(deployment, "research-http")], "remove_default": [],
        }, capability="task.coordinate"),
        entity("agent", "researcher", {
            "model": {"id": "fixture-model", "version": "1.0.0"},
            "instructions": "Research and publish findings.",
            "bindings": [tool_binding(deployment, "research-http")], "remove_default": [],
        }),
    ]
    for entry in entries:
        api_request(base, "/api/registry", entry, token=token)
    approve(base, tenant, token, entries)
    node, address = default_node(base, tenant, token)
    discovered = api_request(base, "/api/discover", {"capability": "web.search", "language": "ja"}, token=token)
    assert {a["node_id"] for a in discovered["agents"]} == {address}
    assert researcher_address(discovered) == address
    return token, node


def start_research(base, token, node):
    opened = open_agent_thread(base, token, node, "Cluster recovery acceptance",
                               "Compare Rust web frameworks", "coordinator")
    return opened["id"]


def interrupt_and_recover_actix(base, thread, token, fixture_status, interrupt_worker):
    """Capture the original Actix Run and completed siblings while held, interrupt the worker, then verify recovery."""
    # The fixture holds the Actix HTTP response unboundedly until the worker is killed,
    # so capture both completed siblings and the original Actix Run ID before interruption.
    before_status = wait_for(
        lambda: status if (status := fixture_status())["remote_effect_started"] else None,
        timeout=300,
        label="Actix external effect",
    )
    actix, before, before_actix_key = capture_pre_interruption_actix(
        base, thread, before_status["effects"], token
    )
    interrupt_worker()
    reconciled_key = reconcile_uncertain_http(
        base, before["id"], lambda: fixture_status()["effects"], token
    )

    def complete():
        value = api_request(base, f"/api/threads/{thread}", token=token)
        return value if len(value["tasks"]) == 4 and all(t["status"] == "COMPLETED" for t in value["tasks"]) else False

    snapshot = wait_for(complete, timeout=600, label="cluster golden path")
    after_status = fixture_status()
    recovered = verify_actix_recovery(
        base, actix["id"], before["id"], before_actix_key, reconciled_key,
        after_status["effects"], after_status["requests"], token,
    )
    assert len(completion_messages(snapshot)) == 4
    return snapshot, recovered


def main():
    from cluster_workload_certificates import provision_root, render

    parser = argparse.ArgumentParser()
    parser.add_argument("--kubeconfig", required=True)
    parser.add_argument("--image", default="aidash:orchestration-local")
    parser.add_argument("--frontend-image", default="aidash-frontend:orchestration-local")
    parser.add_argument("--postgres-image", default="aidash-postgres:17-pgvector-0.8.7")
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

    def activation_scope(job):
        name = job["metadata"]["name"]
        kube("wait", "--for=condition=complete", f"job/{name}", "--timeout=600s")
        log = kube("logs", f"job/{name}")
        (report_dir / f"{name}.log").write_text(log)
        return json.loads(log.strip().splitlines()[-1])

    def service(name, port):
        return {"apiVersion": "v1", "kind": "Service", "metadata": {"name": name}, "spec": {"selector": {"app": name}, "ports": [{"port": port, "targetPort": port}]}}

    def forward(name, remote):
        with socket.socket() as listener:
            listener.bind(("127.0.0.1", 0))
            port = listener.getsockname()[1]
        log = open(report_dir / f"forward-{name}.log", "w")
        logs.append(log)
        proc = subprocess.Popen(["kubectl", "-n", namespace, "port-forward", f"service/{name}", f"{port}:{remote}"], stdout=log, stderr=log, env=env)
        forwards.append(proc)
        return f"http://127.0.0.1:{port}"

    def worker_pods():
        selector = "app.kubernetes.io/instance=ops-a,app.kubernetes.io/component=worker"
        return json.loads(kube("get", "pods", "-l", selector, "-o", "json"))["items"]

    def wait_for_idle_workers():
        kube("wait", "--for=jsonpath={.spec.replicas}=0", "deployment/ops-a-aidash-worker", "--timeout=600s")
        wait_for(lambda: not worker_pods(), timeout=120, label="KEDA scale-to-zero")

    def rollout(name):
        kube("rollout", "status", f"deployment/{name}", "--timeout=180s")

    created = False
    try:
        kube("create", "namespace", namespace)
        created = True
        print(f"Created {args.distribution} acceptance namespace {namespace}", flush=True)
        apply({"apiVersion": "v1", "kind": "ConfigMap", "metadata": {"name": "fixture-code"}, "data": {name: (ROOT / "scripts" / name).read_text() for name in ["golden_path.py", "tool_call_approvals.py", "oidc_fixture.py", "cluster_fixture.py", "administrator_fixture.py"]}})
        fixture = {"apiVersion": "apps/v1", "kind": "Deployment", "metadata": {"name": "fixture"}, "spec": {"replicas": 1, "selector": {"matchLabels": {"app": "fixture"}}, "template": {"metadata": {"labels": {"app": "fixture"}}, "spec": {"automountServiceAccountToken": False, "containers": [{"name": "fixture", "image": "python:3.13-alpine", "command": ["python3", "/scripts/cluster_fixture.py"], "ports": [{"containerPort": 8000}], "volumeMounts": [{"name": "code", "mountPath": "/scripts", "readOnly": True}], "readinessProbe": {"httpGet": {"path": "/status", "port": 8000}}, "resources": {"requests": {"cpu": "50m", "memory": "64Mi"}, "limits": {"cpu": "1", "memory": "256Mi"}}}], "volumes": [{"name": "code", "configMap": {"name": "fixture-code"}}]}}}}
        apply(fixture)
        apply(service("fixture", 8000))
        namespace_uid = kube("get", "namespace", namespace, "-o", "jsonpath={.metadata.uid}")
        migration_jobs, activation_scopes = {}, {}
        frontend_repo, frontend_tag = args.frontend_image.rsplit(":", 1)
        for node in ["a", "b"]:
            release = f"ops-{node}"
            provision_root(apply, release)
            apply({"apiVersion": "v1", "kind": "Secret", "metadata": {"name": f"aidash-{node}"},
                   "stringData": {"REINHARDT_SECRET_KEY": uuid.uuid4().hex + uuid.uuid4().hex}})
            runtime = fixture_runtime(apply, release + "-fixture")
            resources = render(release, namespace, namespace_uid, args.image, args.postgres_image, "aidash_workspace",
                               {"deployment": {"id": f"aidash://{release}"}, "existingSecret": f"aidash-{node}",
                                "frontend": {"image": {"repository": frontend_repo, "tag": frontend_tag}},
                                "providerCredentials": {"settings": None},
                                "keylessEndpoints": {"permittedPrivateOrigins": ["http://fixture:8000"]}})
            for obj in resources:
                apply(obj)
                if obj["kind"] == "Job" and obj["metadata"]["name"] == release + "-migrate-1":
                    migration_jobs[node] = obj
            for role in ("server", "worker"):
                name = f"{release}-aidash-{role}"
                kube("patch", "deployment", name, "--type=strategic", "-p", json.dumps({"spec": {"template": {"spec": runtime}}}))
                rollout(name)
            activation_scopes[node] = activation_scope(migration_jobs[node])
            scaler, = (obj for obj in resources if obj["kind"] == "ScaledObject"
                       and obj["spec"]["scaleTargetRef"]["name"] == f"{release}-aidash-worker")
            kube("wait", "--for=condition=Ready", "scaledobject/" + scaler["metadata"]["name"], "--timeout=180s")
        rollout("fixture")
        fixture_url = forward("fixture", 8000)
        bases = [forward(f"ops-{node}-aidash", 8080) for node in ["a", "b"]]
        for base in bases:
            wait_for(lambda base=base: api_request(base, "/health"), label="cluster server")
        base_a = bases[0]

        def issue_credential(tenant, subject):
            # A Deployment Administrator holds no Tenant authority (#484): the host command issues the first credential.
            return json.loads(kube("exec", "deployment/ops-a-aidash-server", "--", "manage", "issue-subject-credential",
                                   "--tenant", tenant, "--subject", subject, "--label", "acceptance_host", "--expires-in-seconds", "3600").strip().splitlines()[-1])

        identity = administrator_identity(lambda sql: kube(
            "exec", "ops-a-postgres-0", "--", "psql", "-U", "aidash", "-d", "aidash_workspace",
            "-v", "ON_ERROR_STOP=1", "-c", sql))
        admin_token = token_from_output(kube(
            "exec", "deployment/ops-a-aidash-server", "--", "manage", *administrator_command(identity)))
        token, node_name = configure_research(base_a, "aidash://ops-a", "http://fixture:8000", issue_credential, admin_token)

        def approve_calls():
            while not approval_stop.wait(2):
                try:
                    approve_fixture_tool_calls(base_a, token)
                except OSError as error:
                    print(f"--- approval poll unavailable: {error!r}", flush=True)
                except Exception as error:
                    approval_errors.append(str(error))
                    return

        approval_thread = threading.Thread(target=approve_calls, daemon=True)
        approval_thread.start()
        wait_for_idle_workers()
        thread = start_research(base_a, token, node_name)

        def interrupt_worker():
            # KEDA can start several Workers. Interrupt the whole pool to include the holder.
            pods = [pod for pod in worker_pods() if pod["status"]["phase"] == "Running"]
            assert pods, "the external effect must have a running Worker"
            kube("delete", "pod", *(pod["metadata"]["name"] for pod in pods),
                 "--grace-period=0", "--force", "--wait=false")
            kube("scale", "deployment/ops-a-aidash-server", "--replicas=2")
            print(f"Interrupted {len(pods)} Workers after the effect and scaled the server to two", flush=True)

        snapshot, recovered = interrupt_and_recover_actix(
            base_a, thread, token, lambda: api_request(fixture_url, "/status"), interrupt_worker
        )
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
        wait_for_idle_workers()
        observation = api_request(base_a, "/api/deployment", token=admin_token)
        assert observation["enabled"] and observation["namespace"] == namespace
        assert next(d for d in observation["deployments"] if d["role"] == "worker")["ready"] == 0
        assert all(p["name"].startswith("ops-a-") for p in observation["pods"])
        if args.dashboard:
            # The Helm public Service selects frontend Pods; its port-forward is already in bases.
            subprocess.run(["node", "web/scripts/inspect-deployment.mjs"], cwd=ROOT, env={**env, "AIDASH_E2E_URL": base_a, "AIDASH_E2E_DEPLOYMENT_ADMINISTRATOR_TOKEN": admin_token}, check=True)
        assert len(api_request(fixture_url, "/status")["effects"]) == 3
        for node in ["a", "b"]:
            job = migration_jobs[node]
            job["metadata"]["name"] += "-verify"
            apply(job)
            observed_scope = activation_scope(job)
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
