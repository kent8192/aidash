#!/usr/bin/env python3
"""Two real HTTP Nodes, separate PostgreSQL databases and native PostgreSQL search.

Run only against an explicit disposable Kubernetes cluster. The ordinary
case kills the inference worker. The generated case kills Home during embedding,
holds a link outage, and restarts both servers, the worker and PostgreSQL. Provider
requests, durable cuts, image IDs and failures are retained as synthetic evidence.
"""
import argparse
import copy
import hashlib
import json
import subprocess
import urllib.error
import urllib.request
import uuid

from transaction_cluster_acceptance import ADMINISTRATOR, MODEL_FIXTURE_ORIGIN, PEER_SUBJECT, Cluster, ROOT, now
from cluster_runtime import fixture_runtime
from remote_memory_fixture import native_context


def digest(value):
    encoded = json.dumps(value, sort_keys=True, separators=(",", ":"), ensure_ascii=False).encode()
    return "sha256:" + hashlib.sha256(encoded).hexdigest()


def ref(entry):
    return {"id": entry["id"], "version": entry["version"]}


class RemoteMemory(Cluster):
    def __init__(self, args):
        super().__init__(args)
        self.tokens = []
        self.entries = [{}, {}]
        self.fixture_runtimes = {}
        self.evidence = {"started_at": now(), "cases": [], "recovery": "Production leases expire naturally; IDs, fences, budgets and retry counters are never changed by the driver."}

    def apply(self, value):
        role = (value.get("metadata", {}).get("labels") or {}).get("app.kubernetes.io/component")
        if (
            value.get("kind") == "Deployment"
            and value["metadata"]["name"].startswith("tx-")
            and role in {"server", "worker"}
        ):
            value = copy.deepcopy(value)
            node = int(value["metadata"]["name"].split("-")[1])
            if node not in self.fixture_runtimes:
                self.fixture_runtimes[node] = fixture_runtime(super().apply, f"tx-{node}-fixture")
            runtime = self.fixture_runtimes[node]
            spec = value["spec"]["template"]["spec"]
            spec.setdefault("securityContext", {}).update(runtime["securityContext"])
            spec.setdefault("volumes", []).extend(runtime["volumes"])
            container = spec["containers"][0]
            container["env"].extend(runtime["containers"][0]["env"])
            container.setdefault("volumeMounts", []).extend(runtime["containers"][0]["volumeMounts"])
        super().apply(value)

    def user(self, node, path, body=None, method=None):
        request = urllib.request.Request(self.forward(node) + path,
            data=None if body is None else json.dumps(body).encode(), method=method,
            headers={"Authorization": f"Bearer {self.tokens[node]}", "Content-Type": "application/json"})
        try:
            with urllib.request.urlopen(request, timeout=25) as response:
                return response.status, json.load(response)
        except urllib.error.HTTPError as error:
            # Request deserialization failures can be plain text.
            reason = error.read().decode(errors="replace")
            try:
                return error.code, json.loads(reason)
            except json.JSONDecodeError:
                return error.code, reason

    @staticmethod
    def ok(response):
        status, value = response
        assert status == 200, (status, value)
        return value

    def db(self, node, key, task=None, run=None):
        null = "00000000-0000-0000-0000-000000000000"
        result = self.kube("exec", "-i", f"tx-{node}-postgres-0", "--", "psql", "-U", "aidash", "-d", f"tx_{node}",
            "-qAt", "-v", "ON_ERROR_STOP=1", "-v", f"task={task or null}", "-v", f"run={run or null}",
            "-f", "-", value=self.queries[key] + ";\n", check=False)
        assert result.returncode == 0, (key, result.stderr)
        output = result.stdout
        return [json.loads(line) for line in output.splitlines() if line.strip()]

    def provider(self, body=None):
        command = ["exec", "deployment/tx-1-server", "--", "curl", "--fail", "--silent", "--show-error", "--max-time", "10"]
        if body is not None:
            command += ["-H", "Content-Type: application/json", "-d", json.dumps(body)]
        command += ["http://provider:8080/control" if body is not None else "http://provider:8080/status"]
        return json.loads(self.kube(*command).stdout)

    def captured(self, kind, task=None, embedding_input=None):
        state = self.provider()
        assert not state["errors"], state["errors"]
        return [item for item in state["requests"]
                if item["kind"] == kind and (task is None or item.get("task") == task)
                and (embedding_input is None or item.get("body", {}).get("input") == embedding_input)]

    def scale(self, node, role, replicas):
        self.kube("scale", f"deployment/tx-{node}-{role}", f"--replicas={replicas}")
        if replicas:
            self.rollout(f"tx-{node}-{role}")
            if role == "server":
                self.ready(node)
        else:
            self.until(lambda: not self.pods(f"app=tx-{node},role={role}"), f"{node}/{role} stopped")

    def peers_ready(self):
        # A host port-forward becoming ready does not establish Pod-to-Service
        # routing after a rollout. Exercise the path used by authority RPCs.
        for local, remote in ((0, 1), (1, 0)):
            self.until(lambda local=local, remote=remote: self.kube("exec", f"deployment/tx-{local}-server", "--", "curl", "--fail", "--silent", "--max-time", "3", "--output", "/dev/null", f"http://tx-{remote}:8080/.well-known/aidash", check=False).returncode == 0, "peer Service routing after restart")

    def kill(self, node, role):
        pods = self.pods(f"app=tx-{node},role={role}")
        assert len(pods) == 1, (node, role, len(pods))
        pod = pods[0]
        # Force deletion acknowledges the API removal before the old container
        # exits. Kill its actual runtime PID inside this disposable cluster node
        # and observe process death before releasing a held provider response.
        runtime_node = pod["spec"]["nodeName"]
        container = pod["status"]["containerStatuses"][0]["containerID"].removeprefix("containerd://")
        inspected = json.loads(subprocess.check_output(["docker", "exec", runtime_node, "crictl", "inspect", container], text=True))
        pid = int(inspected["info"]["pid"])
        assert pid > 1, inspected["status"]
        subprocess.run(["docker", "exec", runtime_node, "kill", "-STOP", str(pid)], check=True, capture_output=True, text=True)
        self.kube("scale", f"deployment/tx-{node}-{role}", "--replicas=0")
        subprocess.run(["docker", "exec", runtime_node, "kill", "-KILL", str(pid)], check=True, capture_output=True, text=True)
        self.until(lambda: subprocess.run(["docker", "exec", runtime_node, "test", "!", "-e", f"/proc/{pid}"], capture_output=True).returncode == 0, "runtime PID exited after SIGKILL")
        self.kube("delete", "pod", pod["metadata"]["name"], "--grace-period=0", "--force", "--wait=true", "--ignore-not-found")
        self.until(lambda: not self.pods(f"app=tx-{node},role={role}"), "killed Pod disappeared")
        return {"node": node, "role": role, "pod_uid": pod["metadata"]["uid"], "container": container,
                "runtime_node": runtime_node, "runtime_pid": pid, "signal": "SIGKILL", "process_exit_observed": True, "at": now()}

    def providers(self):
        self.apply({"apiVersion": "v1", "kind": "ConfigMap", "metadata": {"name": "provider"},
                    "data": {"fixture.py": (ROOT / "scripts/remote_memory_fixture.py").read_text()}})
        self.apply({"apiVersion": "apps/v1", "kind": "Deployment", "metadata": {"name": "provider"}, "spec": {
            "replicas": 1, "selector": {"matchLabels": {"app": "provider"}}, "template": {
                "metadata": {"labels": {"app": "provider"}}, "spec": {"containers": [{"name": "provider", "image": "python:3.12-alpine",
                    "command": ["python3", "/fixture/fixture.py"],
                    "env": [{"name": "AIDASH_FIXTURE_HOME_NODE", "value": self.nodes[0]["address"]},
                            {"name": "AIDASH_FIXTURE_EXECUTOR_NODE", "value": self.nodes[1]["address"]}],
                    "volumeMounts": [{"name": "fixture", "mountPath": "/fixture"}]}],
                    "volumes": [{"name": "fixture", "configMap": {"name": "provider"}}]}}}})
        self.service("provider", 8080, {"app": "provider"})
        self.rollout("provider")
        for node in range(2):
            self.rollout(f"tx-{node}-server")
            self.ready(node)
        self.peers_ready()
        for node in range(2):
            self.until(lambda node=node: self.kube("exec", f"deployment/tx-{node}-server", "--", "aidash", "activation-provision", check=False).returncode == 0, "activation broker provision")

    def register(self, node, kind, name, config, capabilities=None):
        entry = {"id": name, "version": "1.0.0", "kind": kind, "name": {"en": name}, "description": {"en": "Synthetic cluster fixture"},
                 "capabilities": capabilities or [], "languages": ["en"], "schema": {"type": "object"}, "config": config}
        self.ok(self.user(node, "/api/registry", entry))
        self.ok(self.user(node, f"/api/authorization/{self.tenants[node]}/catalog", {"node": self.nodes[node]["node"], "entry": ref(entry), "expected_revision": 0, "enabled": True}))
        # Hash the canonical stored definition, including server-default fields.
        stored = self.ok(self.user(node, f"/api/registry/{name}/1.0.0"))
        self.entries[node][name] = stored
        return stored

    def deployment(self, node):
        # Registry targets and generation provider pins name the Deployment.
        # Grants, peer mappings and Agent subjects use the full Node address.
        return self.nodes[node]["address"].removesuffix("/" + self.nodes[node]["node"])

    def configure(self):
        # Aidash assigns Tenant names, so each Deployment's Tenant is created first.
        self.tenants = [self.nodes[node]["tenant"] for node in range(2)]
        for node in range(2):
            # Remote Agent names still belong to the policy's local receiving/Home Node.
            # The administrator who registered the Nodes keeps its subject.
            subjects = {"alice": {"kind": "user"}, ADMINISTRATOR: {"kind": "user"},
                        PEER_SUBJECT: {"kind": "service", "node": self.nodes[node]["node"]}, **{f"{self.nodes[n]['address']}/agents/research@1.0.0": {"kind": "agent", "node": self.nodes[node]["node"]} for n in range(2)}}
            bundle = {"tenant": self.tenants[node], "subjects": subjects, "policies": [{"id": "approved-work", "effect": "allow", "subjects": {"any": True}, "actions": ["*"], "resources": {"kinds": ["*"]}}]}
            # Approving the administrator already revised the Tenant's initial policy.
            revision = self.ok(self.api(node, f"/api/authorization/{self.tenants[node]}"))["revision"]
            self.ok(self.api(node, f"/api/authorization/{self.tenants[node]}", {"expected_revision": revision, "bundle": bundle}))
            credential = self.issue_credential(node, self.tenants[node], "alice")
            self.tokens.append(credential["token"])
            # The other Node's alice acts here as a service subject. The Tenant's
            # administrator writes the Peer Mapping, through a browser Mapping (#484).
            peer = self.issue_credential(node, self.tenants[node], PEER_SUBJECT)
            self.ok(self.administer(node, f"/api/authorization/{self.tenants[node]}/peer-mappings", {"node": self.nodes[node]["node"], "source_node": self.nodes[1 - node]["address"], "source_subject": "alice", "credential_id": peer["credential"]["id"], "enabled": True, "expected_revision": 0}))
            model = self.register(node, "model", "model", {
                "provider": "openai_compatible", "model_id": "fixture", "endpoint": MODEL_FIXTURE_ORIGIN + "/v1",
                "context_window": 128000, "provider_max_output_tokens": 4096, "modalities": ["text"], "cost": {},
            })
            source = self.register(node, "source", "thread-retrieval", {
                "schema_version": 1, "source": {"adapter": "workspace_retrieval"},
            })
            self.register(node, "agent", "research", {
                "model": ref(model), "instructions": "Use approved Home memory",
                "bindings": [{"kind": "source", "target": {"registry_deployment": self.deployment(node), **ref(source)},
                              "narrow": {}}],
                "remove_default": [],
            })
        self.embedding = ref(self.register(0, "embedding", "home-embedding", {
            "provider": "openai_compatible", "endpoint": MODEL_FIXTURE_ORIGIN + "/v1",
            "model": "home-vector", "model_version": "1", "dimensions": 3,
        }))
        # Select the Home Tenant's embedding before it has any Thread indexes.
        administrator = self.administrator(0)
        path = f"/api/tenants/{self.tenants[0]}/embedding-settings"
        current = self.ok(administrator.call("GET", path))["settings"]
        selected = self.ok(administrator.call("PUT", path, {
            "embedding": self.embedding, "expected_revision": current["revision"], "confirm": True,
        }))["settings"]
        assert selected["active"] == self.embedding and selected["pending"] is None, selected

    def open_node_thread(self, title, request):
        return self.ok(self.user(0, "/api/threads", self.node_thread_payload(0, title, request)))

    def thread(self):
        opened = self.open_node_thread("Remote memory acceptance", "Find the relevant non-keyword archive marker")
        thread = opened["id"]
        self.ok(self.user(0, f"/api/threads/{thread}/semantic/index", {"expected_revision": 0, "spec": {
            "vector": {"provider": "postgres", "endpoint": "local", "credential_env": None},
            "enabled": True, "auto_context": True, "max_sources": 100, "max_results": 10, "max_result_tokens": 4096, "max_input_bytes": 32768}}))
        entries = []
        for key, owner, text in [("shared", None, "Iridium archive marker: ochre falcon."),
                                 ("exact", f"{self.nodes[1]['address']}/agents/research@1.0.0", "Exact executor marker: silver fern."),
                                 ("other-node", f"{self.nodes[0]['address']}/agents/research@1.0.0", "DO NOT DISCLOSE: Home Agent scope."),
                                 ("other-version", f"{self.nodes[1]['address']}/agents/research@1.0.1", "DO NOT DISCLOSE: other definition version.")]:
            # Workspace Retrieval only considers indexed Thread records here.
            message = self.ok(self.user(0, f"/api/threads/{thread}/channel-messages", {
                "content": text, "idempotency_key": str(uuid.uuid4()),
            }))["message"]
            source = {"kind": "message", "id": message["id"]}
            entry = self.ok(self.user(0, f"/api/threads/{thread}/semantic/entries", {
                "key": key, "expected_revision": 0, "source": source,
                "agent": owner, "metadata": {},
            }))
            assert entry["agent"] == owner and entry["source"] == source, entry
            entries.append(entry)
        expected = {entry["id"] for entry in entries}
        assert len(expected) == len(entries)

        ready = {}

        def indexed():
            listed = self.ok(self.user(0, f"/api/threads/{thread}/semantic/entries"))["entries"]
            ready.clear()
            ready.update((entry["id"], entry) for entry in listed if entry["state"] == "READY")
            return expected <= ready.keys() and all(entry["state"] == "READY" for entry in listed)

        self.until(indexed, "all four scoped Home entries ready")
        # Check the independently read, authoritative READY identities and revisions.
        for entry in entries:
            observed = ready[entry["id"]]
            assert observed["revision"] > 0 and observed["agent"] == entry["agent"], observed
            assert observed["source"] == entry["source"], observed
        return opened, [ready[entry["id"]] for entry in entries]

    def expect_receipt(self, task, agent, thread, entries, grant, run):
        executor = f"{self.nodes[1]['address']}/agents/{agent['id']}@{agent['version']}"
        markers = {None: "ochre falcon", f"{self.nodes[1]['address']}/agents/research@1.0.0": "silver fern"}
        selected = [{"entry_id": entry["id"], "revision": entry["revision"], "agent": entry["agent"],
                     "marker": markers[entry["agent"]]}
                    for entry in entries if entry["agent"] is None or entry["agent"] == executor]
        assert len(selected) == (2 if executor in markers else 1), selected
        expected = {"kind": "inference", "executor": executor, "thread_id": thread,
                    "grant_id": grant, "admission_id": run, "entries": selected}
        self.provider({"expect": {"task": task, "receipt": expected}})

    def activate(self, task, agent):
        grant = str(uuid.uuid4())
        payload = {"id": grant, "node_id": self.nodes[1]["address"], "agent": agent, "ttl_seconds": 1800,
                   "semantic": {"mode": "required_home", "embedding": self.embedding}}
        self.ok(self.user(0, f"/api/tasks/{task}/remote-grants", payload))
        activated = self.ok(self.user(0, f"/api/tasks/{task}/remote-grants/{grant}/activate", {}))
        replay = self.ok(self.user(0, f"/api/tasks/{task}/remote-grants/{grant}/activate", {}))
        assert replay["run_id"] == replay["admission_id"] == activated["run_id"] == activated["admission_id"]
        return grant, activated["run_id"]

    def finish(self, thread, task, run):
        def complete():
            rows = self.db(1, "runs", task, run)
            assert len(rows) == 1 and rows[0]["id"] == run, rows
            assert rows[0]["control"] != "PAUSED" and rows[0]["phase"] != "FAILED", rows
            return rows[0]["phase"] == "COMPLETED"
        self.until(complete, "same remote Run completed", timeout=180)

        def home_result():
            snapshot = self.ok(self.user(0, f"/api/threads/{thread}"))
            tasks = [item for item in snapshot["tasks"] if item["id"] == task]
            assert len(tasks) == 1, tasks
            messages = [message for message in snapshot["messages"]
                        if (message.get("completion") or {}).get("task_id") == task]
            assert len(messages) <= 1, messages
            if tasks[0]["status"] != "COMPLETED" or not messages:
                return None
            message = messages[0]
            assert message["content"] == "Remote result: ochre falcon from the approved Home receipt.", message
            assert message["id"], message
            return message

        # Keep the worker up until the Home has published the result. The
        # same Completion Message must remain visible once delivery quiesces.
        delivered = None

        def published():
            nonlocal delivered
            delivered = home_result()
            return delivered is not None

        self.until(published, "one Home completion for the recovered Task")
        self.scale(1, "worker", 0)
        assert home_result() == delivered, "Home completion changed after worker shutdown"
        return delivered

    def snapshot(self, task, run):
        return {str(node): {key: self.db(node, key, task, run) for key in ("runs", "requests", "origins", "operations", "attempts", "receipts", "usage", "dispatches", "budgets")} for node in range(2)}

    def ordinary(self):
        record = {"name": "ordinary-worker-sigkill", "started_at": now(), "result": "failed"}
        self.evidence["cases"].append(record)
        opened, entries = self.thread()
        task = opened["task"]["id"]
        agent = {"id": "research", "version": "1.0.0"}
        grant, run = self.activate(task, agent)
        self.expect_receipt(task, agent, opened["id"], entries, grant, run)
        record.update(task=task, grant=grant, run=run)
        embeddings = len(self.captured("embedding"))
        self.provider({"hold_inference": True})
        self.scale(1, "worker", 1)
        self.until(lambda: len(self.captured("inference", task)) == 1, "ordinary inference dispatched")
        receipt = self.db(1, "receipts", task, run)
        assert len(receipt) == 1 and len(receipt[0]["receipt"]["sources"]) == 2, receipt
        assert native_context(self.captured("inference", task)[0]["body"])[1] == receipt[0]["receipt"]
        record["cut"] = self.snapshot(task, run)
        record["killed"] = self.kill(1, "worker")
        self.provider({"hold_inference": False})
        self.scale(1, "worker", 1)
        record["home_completion"] = self.finish(opened["id"], task, run)
        assert len(self.captured("embedding")) == embeddings + 1, "durable receipt replay must avoid another embedding"
        assert len(self.captured("inference", task)) == 2, self.captured("inference", task)
        assert self.db(1, "receipts", task, run) == receipt
        assert all(native_context(item["body"])[1] == receipt[0]["receipt"]
                   for item in self.captured("inference", task))
        record["recovered"] = self.snapshot(task, run)
        record["result"] = "passed"

    def descriptor(self, node, name):
        entry = self.entries[node][name]
        return {"node_id": self.deployment(node), "entry": ref(entry), "digest": digest(entry), "configuration_digest": digest(entry["config"])}

    def generated_task(self, opened, policy_suffix=""):
        thread = opened["id"]
        parent_policy = "remote-parent" + policy_suffix
        child_policy = "remote-child" + policy_suffix
        capability = "unique-parent-specialist" + policy_suffix
        common = {"enabled": True, "permissions": {"roles": [], "groups": [], "attributes": {}}, "approval_required": False,
                  "limits": {"max_agents": 4, "max_concurrent": 4, "max_depth": 4, "lifetime_seconds": 3600}}
        parent = copy.deepcopy(common)
        parent["template"] = copy.deepcopy(self.entries[0]["research"])
        parent["template"]["capabilities"] = [capability]
        parent["embedding"] = {"provider": self.embedding, "calls_per_agent": 10, "call_budget": 40}
        parent["remote"] = {"inference": [self.descriptor(1, "model")]}
        self.ok(self.user(0, f"/api/generation/{self.tenants[0]}/policies/{parent_policy}", {"expected_revision": 0, "spec": parent}))
        parent_task = self.ok(self.user(0, f"/api/threads/{thread}/tasks", {"title": "Generated origin", "description": "Delegate scoped memory research",
            "parent_id": opened["task"]["id"], "requirements": {"capability": capability}}))["id"]
        self.provider({"expect": {"task": parent_task, "receipt": {"kind": "parent"}}})
        assigned = self.ok(self.user(0, f"/api/generation/{self.tenants[0]}/tasks/{parent_task}/assign", {"policy_id": parent_policy, "reason": "Generated ancestor acceptance"}))
        assert assigned["kind"] == "generated", assigned
        self.scale(0, "worker", 1)
        def waiting():
            runs = self.db(0, "runs", parent_task)
            return bool(runs and runs[0]["phase"] == "WAITING")
        self.until(waiting, "actual generated task_create and human_request")
        self.scale(0, "worker", 0)
        tasks = self.ok(self.user(0, f"/api/threads/{thread}"))["tasks"]
        children = [t for t in tasks if t["title"] == "Generated remote research"]
        assert len(children) == 1, tasks
        child = children[0]["id"]
        origins = self.db(0, "origins", child)
        assert len(origins) == 1 and len(origins[0]["subject_chain"]) == 2, origins
        child_spec = copy.deepcopy(common)
        child_spec.update(template=self.entries[1]["research"], approval_required=True,
            remote={"embedding": {"provider": self.descriptor(0, "home-embedding"), "calls_per_agent": 10, "call_budget": 40}})
        self.ok(self.user(1, f"/api/generation/{self.tenants[1]}/policies/{child_policy}", {"expected_revision": 0, "spec": child_spec}))
        intent = {"id": str(uuid.uuid4()), "node_id": self.nodes[1]["address"], "policy_id": child_policy, "policy_revision": 1, "ttl_seconds": 1800, "reason": "Foreign generated child acceptance"}
        route = f"/api/tasks/{child}/remote-generation"
        pending = self.ok(self.user(0, route, intent))
        assert pending["status"] == "PENDING_APPROVAL" and not pending["prepared"], pending
        self.kill(1, "server")
        self.scale(1, "server", 1)
        self.peers_ready()
        assert self.ok(self.user(0, route, intent)) == pending
        assert not self.db(1, "runs", child), "preparation cannot start an unbound Run"
        self.ok(self.user(1, f"/api/generation/{self.tenants[1]}/requests/{pending['request_id']}/control", {"action": "approve", "reason": "Approve the exact cluster intent"}))
        prepared = self.ok(self.user(0, route, intent))
        assert prepared["prepared"] and prepared["agent"] == pending["agent"]
        assert len(self.db(1, "requests", child)) == 1
        return children[0], prepared["agent"], parent_task

    def generated(self):
        record = {"name": "generated-home-sigkill-link-outage-and-restart", "started_at": now(), "result": "failed"}
        self.evidence["cases"].append(record)
        opened, entries = self.thread()
        source = entries[0]
        thread = opened["id"]
        child, agent, parent = self.generated_task(opened)
        task = child["id"]
        # PostgreSQL restarts can legitimately trigger background source reindexing.
        # Count this task's query input so those calls cannot imitate a resend.
        embedding_input = f"{child['title']}\n{child['description']}"
        grant, run = self.activate(task, agent)
        self.expect_receipt(task, agent, thread, entries, grant, run)
        record.update(task=task, grant=grant, run=run, parent=parent, agent=agent)
        baseline = len(self.captured("embedding", embedding_input=embedding_input))
        self.provider({"hold_embedding": True, "hold_inference": True})
        self.scale(1, "worker", 1)
        self.until(lambda: len(self.captured("embedding", embedding_input=embedding_input)) == baseline + 1, "generated embedding dispatched")
        cut = self.snapshot(task, run)
        for node in ("0", "1"):
            usage = cut[node]["usage"]
            assert len(usage) == 1 and usage[0]["state"] == "RESERVED" and usage[0]["purpose"] == "embedding", usage
        old = cut["0"]["usage"][0]
        assert cut["0"]["dispatches"][0]["state"] == "DISPATCHED"
        record["cut"] = cut
        record["killed_home"] = self.kill(0, "server")
        self.provider({"hold_embedding": False})
        def retried():
            retry = self.db(1, "runs", task, run)[0]["pending"]["recovery"]["retry"]
            return retry is not None and retry["count"] > 0

        self.until(retried, "durable outage retry", timeout=40)
        during = self.db(1, "runs", task, run)[0]
        assert during["phase"] != "FAILED" and not self.captured("inference", task), during
        record["during_outage"] = during
        record["killed_worker"] = self.kill(1, "worker")
        record["killed_receiver"] = self.kill(1, "server")
        for node in (0, 1):
            self.kube("delete", "pod", f"tx-{node}-postgres-0", "--grace-period=0", "--force", "--wait=true")
        self.scale(0, "server", 1)
        self.scale(1, "server", 1)
        self.peers_ready()
        self.scale(1, "worker", 1)
        self.until(lambda: len(self.captured("inference", task)) == 1, "fresh generated inference after recovery")
        recovered = self.snapshot(task, run)
        receipts = recovered["1"]["receipts"]
        assert len(receipts) == 1, receipts
        assert native_context(self.captured("inference", task)[0]["body"])[1] == receipts[0]["receipt"]
        for node in ("0", "1"):
            usage = recovered[node]["usage"]
            original = next(u for u in usage if u["attempt_id"] == old["attempt_id"])
            assert original == cut[node]["usage"][0], (node, original, cut[node]["usage"])
            assert any(u["purpose"] == "inference" and u["state"] == "RESERVED" for u in usage), usage
            assert any(u["purpose"] == "embedding" and u["state"] == "SETTLED" and u["reported_tokens"] == 1 for u in usage), usage
        attempts = recovered["0"]["attempts"]
        assert len(attempts) == 2 and len({a["id"] for a in attempts}) == 2, attempts
        assert any(a["state"] == "UNCERTAIN" for a in attempts), attempts
        assert len(self.captured("embedding", embedding_input=embedding_input)) == baseline + 2, "no same-attempt embedding resend"
        record["recovered_before_inference_response"] = recovered
        self.provider({"hold_inference": False})
        record["home_completion"] = self.finish(opened["id"], task, run)
        final = self.snapshot(task, run)
        for node in ("0", "1"):
            usage = final[node]["usage"]
            assert next(u for u in usage if u["attempt_id"] == old["attempt_id"])["state"] == "RESERVED"
            assert len(usage) == 3 and sum(u["state"] == "SETTLED" for u in usage) == 2, usage
            budget = next(b for b in final[node]["budgets"] if b["request_id"] == usage[0]["request_id"])
            assert budget["used_tokens"] >= 3 and budget["embedding_calls"] >= 2, budget
        record["completed"] = final
        self.ok(self.user(0, f"/api/threads/{thread}/semantic/entries/{source['id']}", {"expected_revision": source["revision"]}, "DELETE"))
        assert self.user(0, f"/api/tasks/{task}/remote-grants/{grant}/semantic")[0] == 403
        assert self.user(1, f"/api/executions/{run}")[0] == 403
        control = self.ok(self.user(1, f"/api/executions/{run}/management"))
        assert not {"context", "pending", "error"}.intersection(control), control
        assert control["id"] == run and control["phase"] == "COMPLETED", control
        assert self.user(1, f"/api/executions/{run}/management", {"action": "cancel"})[0] == 409
        record["content_free_control"] = control
        record["result"] = "passed"

    def save(self):
        self.evidence["finished_at"] = now()
        (self.directory / "remote-memory.json").write_text(json.dumps(self.evidence, indent=2) + "\n")
        try:
            (self.directory / "provider-requests.json").write_text(json.dumps(self.provider(), indent=2) + "\n")
            images = [(p["metadata"]["name"], [c.get("imageID") for c in p.get("status", {}).get("containerStatuses", [])]) for p in self.pods("")]
            (self.directory / "images-final.json").write_text(json.dumps(images, indent=2) + "\n")
        except Exception as error:
            (self.directory / "capture-error.txt").write_text(type(error).__name__)
        for node in range(2):
            for role in ("server", "worker"):
                if not self.pods(f"app=tx-{node},role={role}"):
                    (self.directory / f"node-{node}-{role}.log").write_text("Deployment scaled to zero; no live pod log.\n")
                    continue
                log = self.kube("logs", f"deployment/tx-{node}-{role}", "--tail=300", check=False)
                (self.directory / f"node-{node}-{role}.log").write_text(log.stdout + log.stderr)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--kubeconfig", required=True)
    parser.add_argument("--distribution", choices=["kubernetes"], required=True)
    parser.add_argument("--image", required=True)
    parser.add_argument("--postgres-image", required=True)
    parser.add_argument("--queries", required=True)
    parser.add_argument("--keep", action="store_true")
    args = parser.parse_args()
    args.nodes, args.repetitions, args.phase, args.lifecycle = [2], 1, None, ["remote-semantic-memory"]
    cluster = RemoteMemory(args)
    print(f"Evidence: {cluster.directory}", flush=True)
    try:
        cluster.provision(2)
        cluster.providers()
        cluster.configure()
        cluster.ordinary()
        print("Ordinary worker recovery passed", flush=True)
        cluster.generated()
        print("Generated lineage, Home outage and restart recovery passed", flush=True)
    except Exception as error:
        cluster.evidence["error"] = f"{type(error).__name__}: {error}"
        raise
    finally:
        cluster.save()
        cluster.close()


if __name__ == "__main__":
    main()
