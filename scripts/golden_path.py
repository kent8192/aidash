#!/usr/bin/env python3
"""Two real Aidash nodes with protocol fixtures, PostgreSQL, NATS and SIGKILL.

The deterministic model server is a test double, not a live model-quality test.
Only task-created databases and child processes are removed by this script.
"""

import argparse
import collections
import hashlib
import http.server
import json
import os
import pathlib
import runpy
import secrets
import signal
import select
import socket
import socketserver
import subprocess
import tempfile
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid

import tool_call_approvals
from administrator_fixture import administrator_identity, issue_administrator
from oidc_fixture import IdentityProvider, oidc_environment, tenant_administrator

ROOT = pathlib.Path(__file__).resolve().parents[1]


# Leave room for heavily loaded CI runners to serve authorized reads (#404).
API_TIMEOUT = 60


def api_request(base, path, body=None, token=None, headers=None, timeout=API_TIMEOUT):
    request = urllib.request.Request(
        base + path,
        data=None if body is None else json.dumps(body).encode(),
        headers={"Content-Type": "application/json", **({"Authorization": f"Bearer {token}"} if token else {}), **(headers or {})},
    )
    with urllib.request.urlopen(request, timeout=timeout) as response:
        return json.load(response)


def default_node(base, tenant, token):
    """The name and the address of the Tenant's default Node, which new Threads and Runs use.

    `token` must be a Tenant subject's (#484).
    """
    node = next(node for node in api_request(base, f"/api/tenants/{tenant}/nodes", token=token) if node["default"])
    return node["name"], node["address"]


def open_agent_thread(base, token, node, title, request, agent):
    """Open on the Node by name and claim the returned root Task for the selected Agent."""
    opened = api_request(
        base, "/api/threads",
        {"title": title, "request": request, "target_kind": "node", "target": {"id": node, "version": "1"}},
        token=token,
    )
    task = opened["task"]
    api_request(
        base, f"/api/tasks/{task['id']}/claim",
        {"revision": task["revision"], "agent": {"id": agent, "version": "1.0.0"}},
        token=token,
    )
    return opened


def host_credential_issuer(manage, env):
    """An `issue(tenant, subject)` that mints a Subject Credential with `manage issue-subject-credential` (#484).

    A Deployment Administrator holds no Tenant authority, so the first
    credential of a Tenant comes from the host: the command opens the
    Deployment's database with `env` (the server's own settings) and never goes
    through HTTP.
    """
    def issue(tenant, subject):
        output = subprocess.run([str(manage), "issue-subject-credential", "--tenant", tenant, "--subject", subject,
                                 "--label", "acceptance_host", "--expires-in-seconds", "3600"],
                                cwd=ROOT, env=env, capture_output=True, text=True, check=True, timeout=120).stdout
        return json.loads(output.strip().splitlines()[-1])
    return issue


def host_issuer_env(manage, env):
    """Playwright's AIDASH_E2E_MANAGE and AIDASH_E2E_HOST_ENV, which let a live spec issue a Tenant's first Subject Credential (#484)."""
    return {"AIDASH_E2E_MANAGE": str(manage), "AIDASH_E2E_HOST_ENV": json.dumps({key: value for key, value in env.items() if os.environ.get(key) != value})}


def tenant_subject(base, label, subject, issue, agents=(), subject_kind="user", extra_subjects=None,
                   *, administrator_token, preserve_seeded_subjects=False):
    """Create a Tenant whose policy lets its subjects do anything, and issue `subject` a credential.

    Only Tenant subjects register definitions and run work (#371). The
    Deployment Administrator creates the Tenant and writes its policy, but holds
    no Tenant authority (#484): `issue(tenant, subject)` mints the credential
    from the host. `agents` name Agents as subjects: `id@version` for one that
    executes on the Tenant's default Node, or the full subject of one that
    executes elsewhere. Every Agent subject belongs to this Tenant's local
    default Node, even when its subject name identifies a remote Agent. The
    default Node is read with the credential, so Agent subjects join the policy
    in a second replacement.
    Fixtures using the Conductor preserve the subjects and their groups and
    roles installed when the Tenant was created.
    """
    tenant = api_request(base, "/api/tenants", {"label": label}, token=administrator_token)["name"]
    policy_path = f"/api/authorization/{tenant}"
    initial = api_request(base, policy_path, token=administrator_token)["bundle"] if preserve_seeded_subjects else {}

    def replace(subjects, revision):
        bundle = {
            **initial,
            "tenant": tenant,
            "subjects": subjects,
            "policies": [{"id": "fixture-work", "effect": "allow", "subjects": {"any": True},
                          "actions": ["*"], "resources": {"kinds": ["*"]}}],
        }
        api_request(base, policy_path, {"expected_revision": revision, "bundle": bundle}, token=administrator_token)

    # A non-user subject names its owning Node. Before any credential exists the
    # Deployment Administrator reads it from the deleted-Node view purge uses.
    owner = None
    if subject_kind != "user":
        owner = next(row for row in api_request(base, f"/api/tenants/{tenant}/nodes?include_deleted=true", token=administrator_token)
                     if row["default"])["name"]
    subjects = {
        **initial.get("subjects", {}),
        subject: {"kind": subject_kind, "node": owner},
        **(extra_subjects or {}),
    }
    replace(subjects, 1)
    credential = issue(tenant, subject)
    if agents:
        node, address = default_node(base, tenant, token=credential["token"])
        subjects.update({(agent if "/agents/" in agent else f"{address}/agents/{agent}"): {"kind": "agent", "node": node} for agent in agents})
        replace(subjects, api_request(base, policy_path, token=administrator_token)["revision"])
    return tenant, credential


def approve(base, tenant, token, entries):
    """Approve definitions in the Tenant's catalog as one dependency closure, so its subjects may run them."""
    node, _ = default_node(base, tenant, token)
    approvals = [{"entry": {"id": entry["id"], "version": entry["version"]}, "enabled": True, "expected_revision": 0} for entry in entries]
    api_request(base, f"/api/authorization/{tenant}/catalog/approvals", {"node": node, "approvals": approvals}, token=token)


def deployment_key_id(endpoint):
    """The key ID the Deployment at `endpoint` publishes at `/.well-known/aidash`."""
    return api_request(endpoint, "/.well-known/aidash")["key"]["id"]


def register_node(base, tenant, source_address, endpoint, administrator, reachable=None):
    """Let the Tenant's default Node accept `source_address`, reached at `endpoint`.

    Only a Tenant Administrator registers a Node (#484), so `administrator` is
    a `BrowserSession` acting through the Tenant's Mapping (see
    `oidc_fixture.tenant_administrator`). The registration pins the key the
    Deployment at `endpoint` publishes now, and allows atomic transactions. A
    registration that exists is replaced. `reachable` is where this script can
    read the key from when `endpoint` is only reachable from inside the cluster.
    """
    node = next(node for node in administrator.api(f"/api/tenants/{tenant}/nodes") if node["default"])["name"]
    path = f"/api/tenants/{tenant}/nodes/{node}/registrations"
    existing = [row for row in administrator.api(path) if row["source_node"] == source_address]
    return administrator.api(path, {"source_node": source_address, "endpoint": endpoint, "key_id": deployment_key_id(reachable or endpoint),
                                    "atomic_transactions": True, "enabled": True, "expected_revision": existing[0]["revision"] if existing else 0})


DEFAULT_FEDERATION_TOOLS = ["task_create", "deliverable_note", "thread_message", "thread_read", "thread_observe",
                            "memory_list", "memory_grep", "memory_read", "memory_amend", "human_request",
                            "skill_asset_read"]


def list_federation_tools(base, tenant, source_address, administrator, tools, hosts=()):
    """Add `tools` (names or patterns) to both Federation tool lists of the default Node's registration of
    `source_address` (ADR 0139): the Request this Node sends it and the Allowance it grants it. A scenario
    calls this on both Nodes, since a remote Run uses only what both lists name. Returns the record."""
    node = next(node for node in administrator.api(f"/api/tenants/{tenant}/nodes") if node["default"])["name"]
    path = f"/api/tenants/{tenant}/nodes/{node}/registrations"
    record = next(row for row in administrator.api(path) if row["source_node"] == source_address)
    request = record["tool_request"]
    lists = {"revision": record["revision"],
             "request": {"tools": sorted(set(request["tools"]) | set(tools)), "hosts": sorted(set(request["hosts"]) | set(hosts))},
             "allowance": sorted(set(record["tool_allowance"]) | set(tools)),
             "block": record["tool_block"]}
    encoded = urllib.parse.quote(source_address, safe="")
    status, parsed = administrator.call("PUT", f"{path}/{encoded}/tool-lists", lists)
    if status >= 400:
        raise RuntimeError(f"{path}/{encoded}/tool-lists answered {status}: {parsed}")
    return parsed


def generate_deployment_key(binary, directory, env, hosted_model_origins=()):
    """Create a Deployment Key in `directory` and return the settings directory that names it.

    Federation is on unless the settings turn it off; a Deployment federates
    once its `[deployment.key]` file exists. `hosted_model_origins` declares
    model servers the Deployment runs itself (ADR 0104).
    """
    directory = pathlib.Path(directory)
    directory.mkdir(parents=True, exist_ok=True)
    (directory / "base.toml").write_text(f'[deployment]\nhosted_model_origins = {json.dumps(list(hosted_model_origins))}\n\n'
                                         f'[deployment.key]\nfile = "{directory / "deployment-key.pem"}"\n')
    subprocess.run([str(pathlib.Path(binary).resolve().parent / "manage"), "deployment-key", "generate"], cwd=ROOT,
                   env={**env, "REINHARDT_SETTINGS_DIR": str(directory)}, stdout=subprocess.DEVNULL, check=True, timeout=120)
    return directory


def wait_for_node_purge(poll_nodes, target, child, lifecycle_stop, timeout=90.0, poll_timeout=15.0):
    """Poll until the owned lifecycle worker purges `target`, tolerating slow individual polls."""
    deadline = time.monotonic() + timeout
    while not lifecycle_stop.is_set() and time.monotonic() < deadline:
        if child.poll() is not None:
            raise RuntimeError("Owned lifecycle worker exited before purge")
        request_timeout = max(1.0, min(poll_timeout, deadline - time.monotonic()))
        try:
            rows = poll_nodes(request_timeout)
        except (OSError, urllib.error.URLError):
            if lifecycle_stop.wait(0.2):
                break
            continue
        row = next(row for row in rows if row["name"] == target)
        if row["state"] == "purged":
            assert row["retained_storage_bytes"] == 0 and row["deletion"]["purged_at"], "Incomplete purge projection"
            return row
        if lifecycle_stop.wait(0.2):
            break
    if lifecycle_stop.is_set():
        return None
    raise TimeoutError("Owned lifecycle worker did not complete purge")


def wait_for(fn, timeout=120, label="condition"):
    deadline = time.monotonic() + timeout
    last = None
    while time.monotonic() < deadline:
        try:
            value = fn()
            if value:
                return value
        except (OSError, urllib.error.URLError) as error:
            last = error
        time.sleep(0.2)
    raise AssertionError(f"Timed out waiting for {label}: {last}")


def reconcile_uncertain_http(base, run_id, effects, token):
    """Confirm a lost HTTP result from the fixture's recorded external receipt."""
    def uncertain():
        run = api_request(base, f"/api/executions/{run_id}", token=token)["run"]
        if run["phase"] == "WAITING" and run["state"]["data"]["reason"] == "reconciliation":
            return run["state"]["data"]
        return None

    waiting = wait_for(uncertain, label="uncertain HTTP invocation after Worker crash")
    key = waiting["key"]
    receipts = effects()
    assert key in receipts, "Reconciliation requires the exact external invocation receipt"
    api_request(base, f"/api/human-requests/{waiting['request_id']}/answer", {"result": receipts[key]}, token=token)
    return key


FIXTURE_TOOLS = ("research-http", "http-runner-tool", "mcp-runner-tool")


def fixture_approval(request):
    """Whether `request` is a pending approval of the owned fixture's exact external call."""
    return request.get("response") is None and request.get("kind") == "APPROVAL_REQUIRED" and any(
        (request.get("prompt") or "").startswith(f"Approve this exact external tool action once? Tool: {tool}@")
        for tool in FIXTURE_TOOLS
    )


def page_items(base, path, token):
    first_path = path
    while True:
        page = api_request(base, path, token=token)
        yield from page["items"]
        cursor = page["next_cursor"]
        if cursor is None:
            return
        path = first_path + ("&" if "?" in first_path else "?") + f"cursor={urllib.parse.quote(cursor, safe='')}"


def latest_task_run(base, task, token):
    return next(iter(api_request(base, f"/api/tasks/{task}/executions", token=token)["items"]), None)


def task_runs(base, task, token):
    return list(page_items(base, f"/api/tasks/{task}/executions", token))


def completed_run(base, run_id, token):
    run = api_request(base, f"/api/executions/{run_id}", token=token)["run"]
    return run if run["phase"] == "COMPLETED" else None


def capture_pre_interruption_actix(base, thread, effects, token):
    """Capture both completed siblings, the sole original Actix Run, and its held effect before interruption."""
    tasks = api_request(base, f"/api/threads/{thread}", token=token)["tasks"]
    completed = {task["title"] for task in tasks if task["status"] == "COMPLETED"}
    assert {"Axum", "Rocket"} <= completed, f"Expected Axum and Rocket completed before Actix interruption: {tasks}"
    actix = next(task for task in tasks if task["title"] == "Actix")
    runs = task_runs(base, actix["id"], token)
    assert len(runs) == 1, f"Expected exactly one pre-interruption Actix Run, got {runs}"
    actix_keys = [key for key, value in effects.items() if value.get("topic") == "Actix"]
    assert len(actix_keys) == 1, f"Expected one Actix external effect before interruption, got {effects}"
    assert len(effects) == 3, f"Expected three recorded external effects before interruption, got {effects}"
    return actix, runs[0], actix_keys[0]


def verify_actix_recovery(base, actix_id, before_run_id, before_actix_key, reconciled_key, effects, requests, token):
    """Verify recovery completed the exact pre-interruption Actix Run with no replacement execution or replayed effect."""
    assert reconciled_key == before_actix_key, (
        f"Reconciled key {reconciled_key} does not match pre-interruption Actix effect {before_actix_key}"
    )
    recovered = wait_for(lambda: completed_run(base, before_run_id, token), label="same durable research run")
    assert recovered["id"] == before_run_id
    runs = task_runs(base, actix_id, token)
    assert [run["id"] for run in runs] == [before_run_id], f"Unexpected replacement Actix execution: {runs}"
    assert len(effects) == 3, f"Expected exactly three external effects after recovery, got {effects}"
    assert requests[reconciled_key] == 1, "An uncertain Unsafe HTTP invocation must not be replayed automatically"
    assert sum(requests.values()) == 3, f"Unexpected duplicate external HTTP invocation: {requests}"
    events = api_request(base, "/api/events", token=token)["events"]
    assert any(e["kind"] == "execution.recovered" and e["data"].get("run_id") == recovered["id"] for e in events)
    return recovered


def approve_fixture_external_requests(base, token):
    """Approve only the owned fixture's exact external-call continuations of Runs executing for another Node.

    Such a Run asks this Node through a human request; a Run on this Node raises a Tool call
    approval, which approve_fixture_tool_calls answers.

    An answer that does not arrive is answered again on the next poll; a second
    answer to an approval that was already answered is refused with 409.
    """
    for request in page_items(base, "/api/human-requests", token):
        if fixture_approval(request):
            api_request(base, f"/api/human-requests/{request['id']}/answer", {"approved": True}, token=token)
            print(f"--- approved {request['id']}", flush=True)


def approve_fixture_tool_calls(base, token):
    """Allow once each exact call of the owned fixture's tools that a Run on this Node asks a Tool call approval for.

    `token` must be a Tenant subject's: a Deployment Administrator cannot list a Tenant's approvals.
    """
    for card in tool_call_approvals.pending(lambda path: api_request(base, path, token=token)):
        if card.get("tool") in FIXTURE_TOOLS:
            tool_call_approvals.decide(lambda path, body: api_request(base, path, body, token=token), card, True)


def diagnose(base, token, tenant, thread, database, psql):
    """Print a stalled Thread's Runs and human requests from the database, then its Tenant's state through the API."""
    def show(label, value):
        print(f"--- {label}: {json.dumps(value, ensure_ascii=False)}", flush=True)

    # The database answers even when the API is too slow to (#386).
    for label, query in [
        ("runs", "SELECT id, agent_id, phase, control, step, causes, pending_human_request_id FROM task_executions ORDER BY updated_at"),
        ("human requests", "SELECT run_id, kind, left(prompt, 160), response IS NOT NULL, coalesce(answered_by, ''), to_char(created_at, 'HH24:MI:SS') FROM human_requests ORDER BY created_at"),
        ("decision count", "SELECT count(*) FROM authorization_decisions"),
        ("decisions by action", "SELECT action, count(*) FROM authorization_decisions GROUP BY action ORDER BY 2 DESC LIMIT 15"),
        ("decisions by subject", "SELECT left(subject, 80), count(*) FROM authorization_decisions GROUP BY 1 ORDER BY 2 DESC LIMIT 8"),
        # Rows of one transaction share its timestamp, so these are the largest audits.
        ("largest decision batches", "SELECT to_char(created_at, 'HH24:MI:SS.MS'), count(*), string_agg(DISTINCT action, ',') FROM authorization_decisions GROUP BY created_at ORDER BY 2 DESC LIMIT 10"),
        ("decisions per 10 s", "SELECT to_char(date_trunc('minute', created_at) + floor(extract(second FROM created_at) / 10) * interval '10 seconds', 'HH24:MI:SS'), count(*) FROM authorization_decisions GROUP BY 1 ORDER BY 1"),
    ]:
        try:
            show(label, psql(database, query).splitlines())
        except subprocess.CalledProcessError as error:
            print(f"--- {label} unavailable: {error!r}", flush=True)
    try:
        snapshot = api_request(base, f"/api/threads/{thread}", token=token)
        show("tasks", [{key: task.get(key) for key in ("id", "title", "status", "parent_id")} for task in snapshot["tasks"]])
        tasks = {task["id"] for task in snapshot["tasks"]}
        requests = page_items(base, "/api/human-requests?state=all", token)
        show("api human requests", [[request["run_id"], request["kind"], request.get("response") is not None] for request in requests])
        for task in tasks:
            for run in page_items(base, f"/api/tasks/{task}/executions", token):
                detail = api_request(base, f"/api/executions/{run['id']}", token=token)["run"]
                response = ((detail.get("state") or {}).get("data") or {}).get("response") or {}
                show(f"run {run['id']}", {**{key: detail.get(key) for key in ("agent_id", "phase", "control", "step", "causes", "state_error")}, "tool_calls": response.get("tool_calls")})
        show("policy", api_request(base, f"/api/authorization/{tenant}", token=token))
        node, _ = default_node(base, tenant, token=token)
        show("catalog", api_request(base, f"/api/authorization/{tenant}/catalog?node={node}", token=token))
        decisions, after = [], 0
        while page := api_request(base, f"/api/authorization/{tenant}/decisions?after={after}&limit=100", token=token):
            decisions += page
            after = page[-1]["sequence"]
        show("decisions", [[d["sequence"], d["created_at"][11:23], d["action"], d["decision"]["allowed"], d["subject"], d["resource_id"]] for d in decisions])
    except (OSError, ValueError, KeyError, TypeError) as error:
        print(f"--- diagnosis failed: {error!r}", flush=True)


def entity(kind, identifier, config, capability="web.search"):
    return {
        "id": identifier, "version": "1.0.0", "kind": kind,
        "name": {"en": identifier.replace("-", " ").title(), "ja": {"coordinator": "調査コーディネーター", "researcher": "調査エージェント"}.get(identifier, identifier)},
        "description": {"en": "Golden path protocol fixture", "ja": "受入試験用のプロトコルフィクスチャ"},
        "capabilities": [capability], "tags": ["acceptance"], "languages": ["ja", "en"],
        "schema": {}, "config": config,
    }


def message_read_state(history, message_id):
    chunks = [
        (
            event["call"].get("arguments", {}),
            event.get("result", {}),
        )
        for event in history
        if event.get("kind") == "tool"
        and event.get("call", {}).get("name") == "thread_read"
        and event.get("call", {}).get("arguments", {}).get("kind") == "message"
        and event.get("call", {}).get("arguments", {}).get("id") == message_id
        and isinstance(event.get("result", {}).get("content"), str)
    ]
    chunks.sort(key=lambda item: item[0].get("offset", 0))
    offset = 0
    content = []
    for arguments, result in chunks:
        if arguments.get("offset", 0) != offset:
            continue
        piece = result["content"]
        content.append(piece)
        offset += len(piece)
        if result.get("next_offset") is None:
            return json.loads("".join(content)), None
    return None, offset


def completion_messages(snapshot):
    return [message for message in snapshot["messages"] if message.get("completion") is not None]


def tool_descriptor(node, transport, alias="research_lookup"):
    """Declare an integration without asserting provider behavior from its config."""
    return {"registry_deployment": node, "provider": "integration." + transport["transport"] + "@1",
            "operation": "invoke", "default_alias": alias, "tier": "integration", "transport": transport}


def tool_binding(node, name, alias="research_lookup"):
    return {"kind": "tool", "target": {"registry_deployment": node, "id": name, "version": "1.0.0"},
            "alias": alias, "narrow": {}}


def native_run_context(body):
    """Read the Task, Thread evidence and executed calls from Native messages."""
    snapshot = {"thread": {"tasks": [], "messages": []}}
    calls = {}
    results = []
    for message in body["messages"]:
        for call in message.get("tool_calls", []):
            calls[call["id"]] = {"name": call["function"]["name"], "arguments": json.loads(call["function"]["arguments"])}
        content = message["content"]
        parts = [{"type": "text", "text": content}] if isinstance(content, str) else content or []
        for part in parts:
            kind = part["type"]
            if kind == "tool_use":
                calls[part["id"]] = {"name": part["name"], "arguments": part["input"]}
                continue
            if kind == "tool_result":
                content = part["content"]
                text = content if isinstance(content, str) else content[0]["text"]
            elif kind == "text" and message["role"] in ("user", "tool"):
                text = part["text"]
            else:
                continue
            envelope = json.loads(text)
            source = envelope.get("source")
            if source in ("identity", "task"):
                snapshot[source] = envelope["content"]
            elif source == "evidence":
                thread = envelope["content"].get("thread", {})
                for field in ("tasks", "messages"):
                    snapshot["thread"][field].extend(thread.get(field, []))
            elif source == "tool":
                invocation = envelope["provenance"]["invocation"]
                if invocation in calls:
                    # A success is read by its tool's own fields; an error keeps its status.
                    result = envelope["content"]
                    if isinstance(result, dict) and result.get("status") in ("done", "waiting"):
                        result = result.get("data", result)
                    results.append({"kind": "tool", "call": calls[invocation], "result": result})
    for field in ("tasks", "messages"):
        records = snapshot["thread"][field]
        snapshot["thread"][field] = list({record["id"]: record for record in records}.values())
    return snapshot, results


def load_first(body, history, calls):
    """Load the deferred tools `calls` need, as a real model must before it calls them (ADR 0250).

    Every Agent is `deferred@1`, so a request offers only the tools that are mandatory, eager or
    already loaded, and a loaded tool can be called after the next model request. Returns `calls`
    once the request offers all of them, else the loads to answer with instead.
    """
    offered = {tool.get("function", tool)["name"] for tool in body.get("tools", [])}
    missing = list(dict.fromkeys(call["name"] for call in calls if call["name"] not in offered))
    if not missing or "capability_load" not in offered:
        return calls
    for event in history:
        # A repeated load would never end; name the reason instead.
        assert event["call"]["name"] != "capability_load" or event["call"]["arguments"]["alias"] not in missing, \
            f"A loaded tool is still not offered: {event}"
    return [{"id": f"load-{alias}", "name": "capability_load", "arguments": {"alias": alias}} for alias in missing]


def researcher_address(discovery):
    """Select the single research Agent approved for this local journey."""
    addresses = [agent["node_id"] for agent in discovery["agents"]
                 if agent["entity"]["id"] == "researcher" and agent["entity"]["version"] == "1.0.0"]
    assert len(addresses) == 1, f"Expected researcher@1.0.0 on one Node, found {addresses}"
    return addresses[0]


class Fixture:
    def __init__(self, node_a=None, node_b=None):
        self.node_a = node_a
        self.node_b = node_b
        self.effects = {}
        self.requests = collections.Counter()
        self.lock = threading.Lock()
        self.remote_effect_started = threading.Event()
        self.release_interrupted_effect = threading.Event()
        self.provider_calls = collections.Counter()

    def infer(self, body):
        # The fixture model is a Keyless endpoint, which receives nothing that
        # only OpenRouter understands (#1169).
        assert "provider" not in body and "session_id" not in body
        self.provider_calls["openrouter"] += 1
        current, history = native_run_context(body)
        task = current["task"]
        thread = current["thread"]
        tools = [(event["call"]["name"], event["result"]) for event in history]
        calls = []
        text = ""

        def call(name, arguments):
            calls.append({"id": f"call-{len(calls)}", "name": name, "arguments": arguments})

        if current["identity"]["agent_id"] in ["http-runner", "mcp-runner"]:
            if not any(name == "research_lookup" for name, _ in tools):
                call("research_lookup", {"message": "plugin roundtrip"})
            else:
                text = "Plugin completed: " + json.dumps(next(result for name, result in tools if name == "research_lookup"))
        elif current["identity"]["agent_id"] == "coordinator":
            children = {child["id"]: child for child in thread["tasks"] if child["parent_id"] == task["id"]}
            completed = {child["title"] for child in children.values() if child["status"] == "COMPLETED"}
            delegated = {event["call"]["arguments"]["task_id"] for event in history if event["call"]["name"] == "task_delegate"}
            # Finish both sibling Runs before starting the tool call that the
            # Worker crash will interrupt.
            pending = [
                result for name, result in tools
                if name == "task_create" and result["id"] not in delegated
                and (result["title"] != "Actix" or {"Axum", "Rocket"} <= completed)
            ]
            if not any(name == "agent_discover" for name, _ in tools):
                call("agent_discover", {"capability": "web.search", "language": "ja"})
            elif not any(name == "task_create" for name, _ in tools):
                for framework in ["Axum", "Actix", "Rocket"]:
                    call("task_create", {"title": framework, "description": f"Research {framework} and cite findings", "requirements": {"capability": "web.search", "language": "ja"}})
            elif pending:
                for result in pending:
                    node = self.node_b if result["title"] == "Actix" else self.node_a
                    if node is None:
                        node = researcher_address(next(value for name, value in tools if name == "agent_discover"))
                    call("task_delegate", {"task_id": result["id"], "node_id": node,
                                           "agent": {"id": "researcher", "version": "1.0.0"}})
            elif any(child["status"] != "COMPLETED" for child in children.values()):
                call("task_wait", {"seconds": 2})
            else:
                results = {}
                for reference in thread["messages"]:
                    message, offset = message_read_state(history, reference["id"])
                    if offset is not None:
                        call("thread_read", {"kind": "message", "id": reference["id"], "offset": offset, "max_chars": 8000})
                        continue
                    completion = message.get("completion")
                    if completion and completion["task_id"] in children:
                        results[completion["task_id"]] = message["content"]
                if not calls:
                    assert results.keys() == children.keys(), "Every child Task must have a readable Completion Message"
                    text = "Axum・Actix・Rocketの調査が完了しました。各エージェントの成果物を統合しました。\n\n" + "\n".join(results.values())
        elif current["identity"]["agent_id"] == "aidash.conductor":
            text = "The default Node received the request."
        elif not any(name == "research_lookup" for name, _ in tools):
            call("research_lookup", {"topic": task["title"]})
        else:
            text = f"{task['title']}: " + str(next(result for name, result in tools if name == "research_lookup"))
        calls = load_first(body, history, calls)
        if "system" in body:
            content = ([{"type": "text", "text": text}] if text else []) + [{"type": "tool_use", "id": c["id"], "name": c["name"], "input": c["arguments"]} for c in calls]
            return {"id": "fixture-message", "type": "message", "role": "assistant", "model": body["model"], "content": content, "stop_reason": "tool_use" if calls else "end_turn", "usage": {"input_tokens": 120, "output_tokens": 50}}
        message = {"role": "assistant", "content": text or None}
        if calls:
            message["tool_calls"] = [{"id": c["id"], "type": "function", "function": {"name": c["name"], "arguments": json.dumps(c["arguments"])}} for c in calls]
        return {"choices": [{"index": 0, "finish_reason": "tool_calls" if calls else "stop", "message": message}], "usage": {"prompt_tokens": 120, "completion_tokens": 50}}

    def handler(self):
        fixture = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *_args):
                pass

            def do_GET(self):
                self.send_response(405)
                self.end_headers()

            def do_POST(self):
                body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                if self.path == "/mcp":
                    if "id" not in body:
                        self.send_response(202)
                        self.end_headers()
                        return
                    if body["method"] == "initialize":
                        result = {"protocolVersion": body["params"]["protocolVersion"], "capabilities": {"tools": {}}, "serverInfo": {"name": "acceptance-mcp", "version": "1.0.0"}}
                    elif body["method"] == "tools/call":
                        assert body["params"]["name"] == "echo"
                        result = {"content": [{"type": "text", "text": json.dumps(body["params"]["arguments"])}], "isError": False}
                    else:
                        raise AssertionError(f"Unexpected MCP method: {body['method']}")
                    response = json.dumps({"jsonrpc": "2.0", "id": body["id"], "result": result}).encode()
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(response)))
                    self.end_headers()
                    self.wfile.write(response)
                    return
                if self.path == "/echo":
                    result = body
                elif self.path == "/research":
                    key = self.headers.get("Idempotency-Key")
                    assert key, "Tool adapter must propagate an idempotency key"
                    with fixture.lock:
                        fixture.requests[key] += 1
                        first = key not in fixture.effects
                        fixture.effects.setdefault(key, {"topic": body["topic"], "finding": f"{body['topic']} protocol fixture result", "source": "https://docs.rs/"})
                        result = fixture.effects[key]
                    if body["topic"] == "Actix" and first:
                        fixture.remote_effect_started.set()
                        fixture.release_interrupted_effect.wait()
                else:
                    result = fixture.infer(body)
                payload = json.dumps(result).encode()
                try:
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(payload)))
                    self.end_headers()
                    self.wfile.write(payload)
                except (BrokenPipeError, ConnectionResetError):
                    pass

        return Handler


OWNER_LOGIN = "aidash_owner"
SERVER_LOGIN = "aidash_server"
WORKER_LOGIN = "aidash_worker"


def provision(database, psql):
    """Create a disposable database with the installed workload roles and extensions."""
    psql("aidash_a", f"CREATE DATABASE {database} OWNER aidash_owner TEMPLATE template0")
    psql(database, (ROOT / "deploy/postgres/workload-roles.sql").read_text())
    psql(database, "CREATE EXTENSION pg_trgm WITH SCHEMA public; CREATE EXTENSION vector")


class NatsProxy(socketserver.ThreadingTCPServer):
    """Bind a private endpoint now; accept connections only after the outage test."""

    daemon_threads = True

    def __init__(self, upstream_port):
        self.upstream_port = upstream_port
        super().__init__(("127.0.0.1", 0), NatsForwarder, bind_and_activate=False)
        self.server_bind()
        self.started = False

    def restore(self):
        self.server_activate()
        self.started = True
        threading.Thread(target=self.serve_forever, daemon=True).start()

    def close(self):
        if self.started:
            self.shutdown()
        self.server_close()


def forward(client, upstream_port):
    with socket.create_connection(("127.0.0.1", upstream_port), timeout=10) as upstream:
        upstream.settimeout(None)
        sockets = (client, upstream)
        try:
            while True:
                ready, _, _ = select.select(sockets, [], [], 30)
                for source in ready:
                    data = source.recv(65536)
                    if not data:
                        return
                    destination = upstream if source is client else client
                    destination.sendall(data)
        except OSError:
            pass


class NatsForwarder(socketserver.BaseRequestHandler):
    def handle(self):
        forward(self.request, self.server.upstream_port)


class KeylessFixtureProxy(socketserver.ThreadingTCPServer):
    """Own a reserved Keyless fixture port for the whole run.

    The nodes permit only the origins fixed at launch, and a dashboard spec's
    Node server cannot adopt a socket bound here. So this proxy takes over the
    held `listener` and forwards each connection to the port the spec publishes
    in `upstream_file` (web/tests/keyless-ports.ts); no other process can claim
    the permitted port between launch and the spec's turn.
    """

    daemon_threads = True

    def __init__(self, listener, upstream_file):
        super().__init__(listener.getsockname(), KeylessFixtureForwarder, bind_and_activate=False)
        self.socket.close()
        self.socket = listener
        self.server_address = listener.getsockname()
        self.upstream_file = upstream_file
        self.started = False

    def start(self):
        self.server_activate()
        self.started = True
        threading.Thread(target=self.serve_forever, daemon=True).start()

    def close(self):
        if self.started:
            self.shutdown()
        self.server_close()


class KeylessFixtureForwarder(socketserver.BaseRequestHandler):
    def handle(self):
        try:
            upstream_port = int(self.server.upstream_file.read_text())
        except (OSError, ValueError):
            # The spec is not serving yet; closing fails the call instead of hanging it.
            return
        try:
            forward(self.request, upstream_port)
        except OSError:
            pass


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--binary", default=os.environ.get("AIDASH_BINARY", "target/debug/aidash"))
    parser.add_argument("--keep", action="store_true", help="Keep the completed local demo running until interrupted")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--dashboard", action="store_true", help="Submit the golden path goal through Chromium instead of the API")
    mode.add_argument("--browser-suite", action="store_true", help="Run the browser suite, except @golden-path specs, after the setup alone")
    args = parser.parse_args()
    from workload_fixture import prepare_services

    run_id = uuid.uuid4().hex[:12]
    with tempfile.TemporaryDirectory(prefix="aidash-golden-workloads-") as temporary:
        workload_root = pathlib.Path(temporary).resolve()
        prepare_services(workload_root, workers=True)
        environment = {
            **os.environ, "AIDASH_TEST_PKI": str(workload_root),
            "AIDASH_POSTGRES_PORT": os.environ.get("AIDASH_POSTGRES_PORT", "0"),
            "AIDASH_NATS_PORT": os.environ.get("AIDASH_NATS_PORT", "0"),
            "AIDASH_FIXTURE_DATABASE": "aidash_a",
        }
        compose = ["docker", "compose", "-f", str(ROOT / "tests/fixtures/compose.yaml"),
                   "-p", f"aidash-acceptance-{run_id}"]

        def psql(database, query):
            return subprocess.check_output(
                [*compose, "exec", "-T", "postgres", "psql", "-U", "aidash", "-d", database,
                 "-tA", "-v", "ON_ERROR_STOP=1", "-c", query], cwd=ROOT, env=environment, text=True,
            ).strip()

        def port(service, internal):
            addresses = subprocess.check_output([*compose, "port", service, str(internal)],
                                                cwd=ROOT, env=environment, text=True)
            return int(addresses.splitlines()[0].rsplit(":", 1)[1])

        try:
            subprocess.run([*compose, "up", "--build", "-d", "--wait", "postgres", "nats"],
                           cwd=ROOT, env=environment, check=True)
            run_acceptance(args, run_id, psql, workload_root, port("postgres", 5432), port("nats", 4222))
        finally:
            subprocess.run([*compose, "down", "--volumes"], cwd=ROOT, env=environment, check=False)


def run_acceptance(args, run_id, psql, workload_root, database_port, nats_port):
    from workload_fixture import issuer_environment

    revision = runpy.run_path(str(ROOT / "scripts/core-capability-evidence.py"))["revision"]
    source = revision()
    binary_sha256 = hashlib.sha256(pathlib.Path(args.binary).read_bytes()).hexdigest()
    query_helper = pathlib.Path(args.binary).resolve().parent / "manage"
    queries = json.loads(subprocess.check_output([str(query_helper), "diagnostics", "acceptance"], text=True))
    db_a, db_b = f"aidash_e2e_{run_id}_a", f"aidash_e2e_{run_id}_b"
    node_a, node_b = f"aidash://acceptance-{run_id}-a", f"aidash://acceptance-{run_id}-b"
    port_a = int(os.environ.get("AIDASH_E2E_PORT_A", "18080"))
    port_b = int(os.environ.get("AIDASH_E2E_PORT_B", "18081"))
    base_a, base_b = f"http://127.0.0.1:{port_a}", f"http://127.0.0.1:{port_b}"
    logs = ROOT / "private" / "acceptance"
    logs.mkdir(parents=True, exist_ok=True)
    (logs / "report.json").unlink(missing_ok=True)
    (logs / "source.json").write_text(json.dumps({"source": source, "binary_sha256": binary_sha256}, indent=2) + "\n")
    children = []
    files = []
    # Binding defaults include File Tools. Enable only disposable fixture
    # storage; command runners remain disabled in the Node's execution profile.
    profile_directory = tempfile.TemporaryDirectory(prefix="aidash-golden-profile-")
    # Each Deployment has its own database and therefore its own object ownership
    # journal. Sharing storage would let either worker erase the other's objects
    # as orphans, including attachments retained during Node deletion.
    profiles = {}
    workloads = {}
    for node in (node_a, node_b):
        directory = pathlib.Path(profile_directory.name) / hashlib.sha256(node.encode()).hexdigest()
        directory.mkdir()
        profile = directory / "profile.json"
        profile.write_text(json.dumps({"admission": True, "storage": str(directory / "storage")}))
        profiles[node] = profile
        workloads[node] = {
            OWNER_LOGIN: issuer_environment(workload_root, directory / "migration"),
            SERVER_LOGIN: issuer_environment(workload_root, directory / "server"),
            WORKER_LOGIN: {"AIDASH_WORKLOAD_DIR": str(workload_root / "worker")},
        }
    # Each Node uses a disposable PostgreSQL Provider Credential Store.
    # The private OIDC issuer lets this script log in as a Tenant Administrator:
    # Node Registrations and Peer Mappings need a browser Mapping, which neither
    # a Deployment Administrator token nor a Subject Credential can stand in for (#484).
    issuer = IdentityProvider(pathlib.Path(profile_directory.name))
    issuer.__enter__()
    # A session outlives the whole run, however long the browser phase takes.
    oidc_environments = {}
    provider_credentials = pathlib.Path(profile_directory.name) / "provider-credentials.json"
    provider_credentials.write_text(json.dumps({"provider_credentials": {
        "fingerprint_key": {"env": "AIDASH_PROVIDER_FINGERPRINT_KEY"},
        "store": {"kind": "postgres", "master_key": {"env": "AIDASH_PROVIDER_STORE_MASTER_KEY"}},
    }}))
    provider_credential_keys = {"AIDASH_PROVIDER_CREDENTIAL_SETTINGS": str(provider_credentials),
                                "AIDASH_PROVIDER_FINGERPRINT_KEY": secrets.token_hex(32),
                                "AIDASH_PROVIDER_STORE_MASTER_KEY": secrets.token_hex(32)}
    # The research cluster runs on Node A alone; scoped_golden_path covers
    # execution across Nodes.
    fixture = Fixture(node_a, node_a)
    fixture_server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), fixture.handler())
    threading.Thread(target=fixture_server.serve_forever, daemon=True).start()
    fixture_url = f"http://127.0.0.1:{fixture_server.server_port}"
    # Keyless model endpoints on loopback reach only origins the Deployment
    # permits, so bind the scoped branch's provider socket before launch and
    # hold it until the provider takes it over; no other process can claim
    # the permitted port in between.
    scoped_provider_socket = socket.socket()
    scoped_provider_socket.bind(("127.0.0.1", 0))
    scoped_provider_port = scoped_provider_socket.getsockname()[1]
    # The dashboard specs reach their Keyless model and embedding fixtures
    # through these ports, one per spec (web/tests/keyless-ports.ts). Each is
    # held from now on and forwarded to the port its spec publishes.
    keyless_upstreams = tempfile.TemporaryDirectory(prefix="aidash-keyless-upstreams-")
    browser_provider_proxies = []
    for index in range(3):
        held = socket.socket()
        held.bind(("127.0.0.1", 0))
        browser_provider_proxies.append(KeylessFixtureProxy(held, pathlib.Path(keyless_upstreams.name) / str(index)))
    browser_provider_ports = [proxy.server_address[1] for proxy in browser_provider_proxies]
    # Registering a Node of another Deployment at a loopback endpoint needs that
    # origin permitted too: both Nodes, and the two ports scoped_golden_path
    # puts its observing proxies on (each held until its proxy takes it over).
    scoped_proxy_sockets = []
    for _ in range(2):
        held = socket.socket()
        held.bind(("127.0.0.1", 0))
        scoped_proxy_sockets.append(held)
    keyless_origins = ",".join([fixture_url, f"http://127.0.0.1:{scoped_provider_port}", base_a, base_b,
                                *(f"http://127.0.0.1:{socket_.getsockname()[1]}" for socket_ in scoped_proxy_sockets),
                                *(f"http://127.0.0.1:{port}" for port in browser_provider_ports)])
    stream_events = []
    nats_proxy = NatsProxy(nats_port)
    # Each Node's Tenant subject credential, by base URL.
    tokens = {}
    administrator_tokens = {}
    framework_keys = {}

    approval_stop = threading.Event()
    local_approvals = threading.Event()
    local_approvals.set()
    approval_errors = []

    def approve_fixture_calls():
        # Poll the bounded approval inbox while the workflow runs.
        while not approval_stop.wait(2):
            if not local_approvals.is_set():
                continue
            for base, token in list(tokens.items()):
                try:
                    approve_fixture_external_requests(base, token)
                    approve_fixture_tool_calls(base, token)
                except OSError as error:
                    # A deliberately unavailable/restarting Node has no approval authority.
                    print(f"--- approval poll of {base} failed: {error!r}", flush=True)
                except Exception as error:
                    approval_errors.append(str(error))

    def watch_slow_sessions():
        # Name every Node A session that has run a statement or held a
        # transaction for over 10 s, with what it last ran and what blocks it,
        # once per statement (#386).
        reported, failed = set(), False
        query = (
            "SELECT pid, state, coalesce(wait_event_type || ':' || wait_event, ''), "
            "round(extract(epoch FROM now() - query_start)), round(extract(epoch FROM now() - xact_start)), "
            "pg_blocking_pids(pid)::text, to_char(query_start, 'HH24:MI:SS.MS'), "
            "left(regexp_replace(query, '[[:space:]]+', ' ', 'g'), 200) "
            "FROM pg_stat_activity WHERE datname = current_database() AND pid <> pg_backend_pid() "
            "AND state <> 'idle' AND (now() - query_start > interval '10 seconds' OR now() - xact_start > interval '10 seconds')"
        )
        while not approval_stop.wait(5):
            try:
                rows = psql(db_a, query).splitlines()
            except subprocess.CalledProcessError as error:
                if not failed:
                    failed = True
                    print(f"--- slow session query failed: {error!r}", flush=True)
                continue
            for row in rows:
                fields = row.split("|")
                if (fields[0], fields[6]) not in reported:
                    reported.add((fields[0], fields[6]))
                    print(f"--- slow session (pid|state|wait|query s|xact s|blockers|started|query): {row}", flush=True)

    key_directories = {}

    def node_env(node, database, port, login, keyed=True):
        env = {**os.environ, **workloads[node][login],
               "DATABASE_URL": f"postgres://{login}@127.0.0.1:{database_port}/{database}?sslmode=verify-full",
               "NATS_URL": f"tls://127.0.0.1:{nats_proxy.server_address[1]}", "AIDASH_DEPLOYMENT_ID": node, "AIDASH_ENDPOINT": f"http://127.0.0.1:{port}", "AIDASH_LISTEN": f"127.0.0.1:{port}", "REINHARDT_SECRET_KEY": framework_keys.setdefault(node, secrets.token_hex(32)), "AIDASH_WEB_DIR": str(ROOT / "web/dist"), "AIDASH_KEYLESS_PRIVATE_ORIGINS": keyless_origins}
        # Browser fixtures create audit/history pages in bursts alongside UI polling.
        env["AIDASH_API_RATE_BURST"] = os.environ.get("AIDASH_API_RATE_BURST", "1000")
        env["AIDASH_CAPABILITY_PROFILE"] = str(profiles[node])
        # Each Deployment holds its own Deployment Key, which it signs Federation tokens with.
        if keyed:
            env["REINHARDT_SETTINGS_DIR"] = str(key_directories[node])
        env.update(provider_credential_keys)
        # The dashboard's public origin is HTTPS, as the issuer requires; the
        # Node itself listens on plain HTTP and sessions carry their cookies by hand.
        env.update(oidc_environments.setdefault(port, oidc_environment(issuer, f"https://127.0.0.1:{port}", idle_seconds=86400)))
        # These disposable Node IDs own their JetStream streams and consumers.
        # When the outage proxy opens, recover real activation delivery as well
        # as event publication instead of retaining fallback for the whole run.
        env["AIDASH_ACTIVATION_BOOTSTRAP"] = "true"
        return env

    def migrate(node, database, port):
        with open(logs / f"{database}-migrate.log", "w") as log:
            subprocess.run([args.binary, "migrate"], cwd=ROOT, env=node_env(node, database, port, OWNER_LOGIN),
                           stdout=log, stderr=log, check=True, timeout=600)

    def administrator(base, tenant, subject):
        """A Tenant Administrator session: `subject` of `tenant` on the Node at `base`, through a browser Mapping."""
        port = int(base.rsplit(":", 1)[1])
        return tenant_administrator(base, f"https://127.0.0.1:{port}", issuer, administrator_tokens[base], tenant, subject)

    def browser(grep_args):
        for proxy in browser_provider_proxies:
            proxy.start()
        browser_report = logs / "browser-report.json"
        browser_env = {**os.environ, "PLAYWRIGHT_JSON_OUTPUT_FILE": str(browser_report), "AIDASH_E2E_URL": base_a, "AIDASH_E2E_REMOTE_URL": base_b, "AIDASH_E2E_KEYLESS_PORTS": ",".join(map(str, browser_provider_ports)), "AIDASH_E2E_KEYLESS_UPSTREAMS": keyless_upstreams.name, "AIDASH_E2E_TOKEN": tokens[base_a], "AIDASH_E2E_TENANT": tenant_a, "AIDASH_E2E_SUBJECT": "alice", **host_issuer_env(pathlib.Path(args.binary).resolve().parent / "manage", node_env(node_a, db_a, port_a, SERVER_LOGIN))}
        browser_env["AIDASH_E2E_DEPLOYMENT_ADMINISTRATOR_TOKEN"] = administrator_tokens[base_a]
        lifecycle_stop = threading.Event()
        lifecycle_errors = []
        lifecycle_thread = None
        if args.browser_suite:
            # This acceptance owner's context has only its isolated Subject credential.
            # DB, Deployment Key and provider settings remain in node_env/launch.
            lifecycle_dir = pathlib.Path(profile_directory.name) / "node-lifecycle"
            lifecycle_dir.mkdir(mode=0o700)
            # Node creation, default, deletion and restore are Tenant administration
            # (ADR 0102): a Tenant Administrator acts through its browser Mapping.
            lifecycle_tenant, lifecycle_subject = tenant_subject(
                base_a, f"Node lifecycle {run_id}", "lifecycle-member", issue_a,
                administrator_token=administrator_tokens[base_a],
                extra_subjects={"lifecycle-administrator": {"kind": "user", "node": None}},
                preserve_seeded_subjects=True)
            lifecycle_administrator = administrator(base_a, lifecycle_tenant, "lifecycle-administrator")
            sibling, _ = default_node(base_a, lifecycle_tenant, lifecycle_subject["token"])
            target = lifecycle_administrator.api(f"/api/tenants/{lifecycle_tenant}/nodes", {"label": "Lifecycle target"})["name"]
            api_request(base_a, "/api/registry", model, token=lifecycle_subject["token"])
            approve(base_a, lifecycle_tenant, lifecycle_subject["token"], [model])
            context_path = lifecycle_dir / "context.json"
            context_path.write_text(json.dumps({"tenant": lifecycle_tenant, "target": target, "sibling": sibling,
                                                "model": {"id": model["id"], "version": model["version"]},
                                                "subject": {"name": "lifecycle-member", "token": lifecycle_subject["token"]},
                                                "administrator": lifecycle_administrator.headers()}))
            context_path.chmod(0o600)
            browser_env["AIDASH_E2E_NODE_LIFECYCLE_FIXTURE"] = str(context_path)

            def lifecycle_worker():
                child = None
                evidence = {"tenant": lifecycle_tenant, "node": target, "source": source, "binary_sha256": binary_sha256}
                try:
                    request_path = lifecycle_dir / "purge-request.json"
                    while not lifecycle_stop.wait(0.1):
                        if request_path.exists():
                            break
                    else:
                        return
                    requested = json.loads(request_path.read_text())
                    assert requested["tenant"] == lifecycle_tenant and requested["node"] == target, "Wrong lifecycle target"
                    path = f"/api/tenants/{lifecycle_tenant}/nodes?include_deleted=true&offset=0&limit=25"
                    row = next(row for row in api_request(base_a, path, token=administrator_tokens[base_a], timeout=30) if row["name"] == target)
                    # A browser signal is not a receipt: reread the committed exact
                    # deletion cycle from the actual owning database before launch.
                    assert row["state"] == "deleting" and row["deletion"]["purge_step"] is not None, "Purge request not committed"
                    assert row["deletion"]["id"] == requested["deletion_id"], "Wrong deletion cycle"
                    assert row["retained_storage_bytes"] == requested["expected_bytes"] > 0, "Wrong retained payload amount"
                    assert source == revision(), "Source changed before lifecycle worker"
                    assert binary_sha256 == hashlib.sha256(pathlib.Path(args.binary).read_bytes()).hexdigest(), "Binary changed before lifecycle worker"
                    evidence["worker_log"] = f"{db_a}-worker-{len(children)}.log"
                    child = launch(node_a, db_a, port_a, "worker")
                    evidence.update({"worker_pid": child.pid, "command": [str(pathlib.Path(args.binary).resolve()), "worker"],
                                     "deletion_id": row["deletion"]["id"], "committed_step": row["deletion"]["purge_step"],
                                     "retained_storage_bytes_before": row["retained_storage_bytes"]})
                    purged = wait_for_node_purge(
                        lambda request_timeout: api_request(
                            base_a, path, token=administrator_tokens[base_a], timeout=request_timeout
                        ),
                        target,
                        child,
                        lifecycle_stop,
                    )
                    if purged is not None:
                        evidence.update({"state": "purged", "retained_storage_bytes": 0, "purged_at": purged["deletion"]["purged_at"]})
                    assert evidence.get("state") == "purged", "Browser ended before purge"
                except Exception as error:
                    # Do not copy request bodies, credentials or private IO errors.
                    evidence["failure"] = type(error).__name__
                    lifecycle_errors.append(type(error).__name__)
                finally:
                    if child is not None:
                        try:
                            if child.poll() is None:
                                child.terminate()
                            try:
                                child.wait(timeout=10)
                            except subprocess.TimeoutExpired:
                                child.kill()
                                child.wait(timeout=10)
                        except Exception as error:
                            evidence["cleanup_failure"] = type(error).__name__
                            lifecycle_errors.append(type(error).__name__)
                        evidence["worker_stopped"] = child.poll() is not None
                    (lifecycle_dir / "worker-evidence.json").write_text(json.dumps(evidence, indent=2))

            lifecycle_thread = threading.Thread(target=lifecycle_worker, name="node-lifecycle-worker")
            lifecycle_thread.start()
        try:
            subprocess.run(["npx", "playwright", "test", *grep_args, "--reporter=list,json"], cwd=ROOT / "web", check=True, env=browser_env)
        finally:
            lifecycle_stop.set()
            if lifecycle_thread is not None:
                lifecycle_thread.join(timeout=30)
                assert not lifecycle_thread.is_alive(), "Owned lifecycle worker cleanup did not finish"
                # Sanitized evidence survives the private credential directory.
                evidence_path = lifecycle_dir / "worker-evidence.json"
                if evidence_path.exists():
                    (logs / "node-lifecycle-worker.json").write_bytes(evidence_path.read_bytes())
        assert not lifecycle_errors, f"Node lifecycle worker fixture failed: {lifecycle_errors}"
        return json.loads(browser_report.read_text())["stats"]["expected"]

    def launch(node, database, port, mode):
        login = WORKER_LOGIN if mode == "worker" else SERVER_LOGIN
        env = node_env(node, database, port, login)
        log = open(logs / f"{database}-{mode}-{len(children)}.log", "w")
        files.append(log)
        child = subprocess.Popen([args.binary, mode], cwd=ROOT, env=env, stdout=log, stderr=log)
        children.append(child)
        return child

    def sse():
        request = urllib.request.Request(base_a + "/api/events/stream", headers={"Authorization": f"Bearer {tokens[base_a]}"})
        try:
            with urllib.request.urlopen(request, timeout=120) as response:
                for line in response:
                    if line.startswith(b"data:"):
                        stream_events.append(json.loads(line[5:]))
                        if stream_events[-1].get("type") == "human.requested":
                            print(f"--- streamed human.requested {stream_events[-1]['data'].get('id')} at {time.strftime('%H:%M:%S')}", flush=True)
            print(f"--- event stream ended after {len(stream_events)} events", flush=True)
        except (OSError, ValueError) as error:
            print(f"--- event stream stopped after {len(stream_events)} events: {error!r}", flush=True)

    try:
        # Create isolated databases; application schema belongs to the native
        # history, which only the owner applies before the servers start.
        provision(db_a, psql)
        provision(db_b, psql)
        for node, database, port in [(node_a, db_a, port_a), (node_b, db_b, port_b)]:
            # Work from a Node of another Deployment runs under the strictest
            # Data Protection Level, which no Tenant Keyless endpoint meets
            # (ADR 0104), so each Node declares the scoped model server its own.
            key_directories[node] = generate_deployment_key(
                args.binary, pathlib.Path(profile_directory.name) / f"deployment-key-{port}", node_env(node, database, port, OWNER_LOGIN, keyed=False),
                hosted_model_origins=[f"http://127.0.0.1:{scoped_provider_port}"])
        migrate(node_a, db_a, port_a)
        migrate(node_b, db_b, port_b)
        launch(node_a, db_a, port_a, "server")
        launch(node_b, db_b, port_b, "server")
        wait_for(lambda: api_request(base_a, "/health"), label="Node A")
        wait_for(lambda: api_request(base_b, "/health"), label="Node B")
        manage = pathlib.Path(args.binary).resolve().parent / "manage"
        for base, node, database, port in [(base_a, node_a, db_a, port_a), (base_b, node_b, db_b, port_b)]:
            environment = node_env(node, database, port, SERVER_LOGIN)
            identity = administrator_identity(lambda sql, database=database: psql(database, sql), environment["AIDASH_OIDC_ISSUER"])
            administrator_tokens[base] = issue_administrator(manage, identity, environment, ROOT)
        issue_a = host_credential_issuer(manage, node_env(node_a, db_a, port_a, SERVER_LOGIN))
        issue_b = host_credential_issuer(manage, node_env(node_b, db_b, port_b, SERVER_LOGIN))
        tenant_a, subject_a = tenant_subject(base_a, "golden-research", "alice", issue_a, administrator_token=administrator_tokens[base_a])
        tenant_b, subject_b = tenant_subject(base_b, "golden-plugins", "bob", issue_b, administrator_token=administrator_tokens[base_b])
        tokens.update({base_a: subject_a["token"], base_b: subject_b["token"]})
        tenants = {base_a: tenant_a, base_b: tenant_b}
        _, address_a = default_node(base_a, tenant_a, tokens[base_a])
        fixture.node_a = fixture.node_b = address_a

        def register(base, entries):
            for entry in entries:
                api_request(base, "/api/registry", entry, token=tokens[base])
            approve(base, tenants[base], tokens[base], entries)

        model = entity("model", "fixture-model", {"provider": "openai_compatible", "model_id": "protocol-fixture", "endpoint": fixture_url + "/v1", "context_window": 256000, "provider_max_output_tokens": 4096, "modalities": ["text"], "cost": {"currency": "USD", "input_per_million": 0}})
        tool = entity("tool", "research-http", tool_descriptor(node_a, {"transport": "http", "endpoint": fixture_url + "/research", "replay": "unsafe"}))
        tool["schema"] = {"type": "object", "required": ["topic"], "properties": {"topic": {"type": "string"}}, "additionalProperties": False}
        register(base_a, [
            model, tool,
            entity("agent", "coordinator", {"model": {"id": "fixture-model", "version": "1.0.0"}, "instructions": "Discover researchers, decompose the goal, delegate, wait and synthesize.", "bindings": [], "remove_default": []}, capability="task.coordinate"),
            entity("agent", "researcher", {"model": {"id": "fixture-model", "version": "1.0.0"}, "instructions": "Research one framework and publish your findings.", "bindings": [tool_binding(node_a, "research-http")], "remove_default": []}),
        ])
        register(base_b, [model])

        def start_agent(base, title, request, agent):
            node, _ = default_node(base, tenants[base], tokens[base])
            return open_agent_thread(base, tokens[base], node, title, request, agent)

        discovered = api_request(base_a, "/api/discover", {"capability": "web.search", "language": "ja"}, token=tokens[base_a])
        assert {a["node_id"] for a in discovered["agents"]} == {address_a}
        threading.Thread(target=sse, daemon=True).start()
        worker_a = launch(node_a, db_a, port_a, "worker")
        remote_worker = launch(node_b, db_b, port_b, "worker")
        threading.Thread(target=approve_fixture_calls, daemon=True).start()
        threading.Thread(target=watch_slow_sessions, daemon=True).start()
        if args.browser_suite:
            nats_proxy.restore()
            browser_scenarios = browser(["--grep-invert", "@golden-path"])
            assert not approval_errors, approval_errors
            assert source == revision(), "Source changed while the browser suite was running"
            assert binary_sha256 == hashlib.sha256(pathlib.Path(args.binary).read_bytes()).hexdigest(), "Binary changed while the browser suite was running"
            report = {"node_a": base_a, "node_b": base_b, "node_ids": [node_a, node_b], "browser_scenarios": browser_scenarios, "source": source, "binary_sha256": binary_sha256}
            (logs / "browser-suite.json").write_text(json.dumps(report, ensure_ascii=False, indent=2))
            print("Browser suite passed:", json.dumps(report, ensure_ascii=False), flush=True)
            return
        if args.dashboard:
            created = json.loads(subprocess.check_output(["node", "web/scripts/start-goal.mjs"], cwd=ROOT, text=True, env={**os.environ, "AIDASH_E2E_URL": base_a, "AIDASH_E2E_TOKEN": tokens[base_a], "AIDASH_E2E_TENANT": tenant_a, "AIDASH_E2E_SUBJECT": "alice"}))
        else:
            created = start_agent(base_a, "Rustフレームワークの競合調査", "Rust製Webフレームワークについて競合調査して", "coordinator")
        thread = created["id"]
        # The coordinator waits for both sibling Runs before delegating Actix.
        # Like scoped recovery (#321), this waits for progress, not a latency bound.
        if not fixture.remote_effect_started.wait(300):
            diagnose(base_a, tokens[base_a], tenant_a, thread, db_a, psql)
            raise AssertionError("The Actix research tool was never invoked")

        with fixture.lock:
            before_effects = dict(fixture.effects)
        actix, before, before_actix_key = capture_pre_interruption_actix(base_a, thread, before_effects, tokens[base_a])

        worker_a.kill()
        worker_a.wait(timeout=10)
        fixture.release_interrupted_effect.set()
        print("Killed Node A worker after the Actix tool effect, before result persistence", flush=True)
        worker_a = launch(node_a, db_a, port_a, "worker")
        reconciled_key = reconcile_uncertain_http(base_a, before["id"], lambda: dict(fixture.effects), tokens[base_a])

        def complete():
            snapshot = api_request(base_a, f"/api/threads/{thread}", token=tokens[base_a])
            failures = [t for t in snapshot["tasks"] if t["status"] in ["FAILED", "CANCELLED"]]
            if failures:
                print("Task failure:", json.dumps(failures), flush=True)
                return False
            return snapshot if len(snapshot["tasks"]) == 4 and all(t["status"] == "COMPLETED" for t in snapshot["tasks"]) else False

        try:
            snapshot = wait_for(complete, timeout=600, label="all four tasks and Completion Messages")
        except AssertionError:
            diagnose(base_a, tokens[base_a], tenant_a, thread, db_a, psql)
            raise
        with fixture.lock:
            after_effects = dict(fixture.effects)
            after_requests = dict(fixture.requests)
        recovered = verify_actix_recovery(
            base_a, actix["id"], before["id"], before_actix_key, reconciled_key,
            after_effects, after_requests, tokens[base_a],
        )
        assert len(completion_messages(snapshot)) == 4
        assert fixture.provider_calls["openrouter"] > 0
        # Subject event delivery checks each frame's provenance and runs a
        # minute or two behind on a CI runner (#404).
        wait_for(lambda: any(e["type"] == "task.completed" for e in stream_events), timeout=300, label="SSE result delivery")
        pending_events = int(psql(db_a, queries["pending_events"]))
        assert pending_events > 0, "Outage must leave durable events awaiting publication"
        assert int(psql(db_a, queries["inbox"])) == 0
        print(f"Servers, workers and SIGKILL recovery passed with NATS unavailable; {pending_events} events queued", flush=True)
        nats_proxy.restore()
        wait_for(lambda: int(psql(db_a, queries["pending_events"])) == 0, label="outbox flush after broker recovery")
        wait_for(lambda: int(psql(db_a, queries["inbox"])) > 0, label="JetStream durable consumption")
        assert len({e["id"] for e in stream_events}) == len(stream_events)
        last_sequence = stream_events[-1]["sequence"]
        replay = api_request(base_a, f"/api/events?after={last_sequence - 1}", token=tokens[base_a])["events"]
        assert replay[0]["sequence"] == last_sequence
        plugin_runs = []
        for base, agent_id, tool_config in [
            (base_b, "http-runner", {"transport": "http", "endpoint": fixture_url + "/echo", "replay": "unsafe"}),
            (base_a, "mcp-runner", {"transport": "mcp", "endpoint": fixture_url + "/mcp", "tool_name": "echo", "replay": "read_only", "idempotency_argument": None}),
        ]:
            tool_id = agent_id + "-tool"
            node = node_a if base == base_a else node_b
            register(base, [
                entity("tool", tool_id, tool_descriptor(node, tool_config)),
                entity("agent", agent_id, {"model": {"id": "fixture-model", "version": "1.0.0"}, "instructions": "Verify the registered plugin, then return its result.", "bindings": [tool_binding(node, tool_id)], "remove_default": []}),
            ])
            plugin_conversation = start_agent(base, agent_id, "Execute the configured plugin", agent_id)
            plugin_thread = plugin_conversation["id"]
            result = wait_for(lambda base=base, plugin_thread=plugin_thread, task_id=plugin_conversation["task"]["id"]: next((t for t in api_request(base, f"/api/threads/{plugin_thread}", token=tokens[base])["tasks"] if t["id"] == task_id and t["status"] == "COMPLETED"), None), label=agent_id)
            assert result["status"] == "COMPLETED"
            plugin_runs.append(agent_id)
        # This branch is mandatory: legacy recovery alone cannot establish
        # subject-scoped authority or the remote grant/admission contract.
        from scoped_golden_path import verify
        # Scoped scenarios own their exact Home approval poller; completed local
        # fixtures do not need a second full-state poller during fault injection.
        local_approvals.clear()
        scoped = verify(base_a, base_b, node_a, node_b, remote_worker, scoped_provider_socket,
                        lambda: launch(node_b, db_b, port_b, "worker"),
                        lambda: {"admissions": int(psql(db_b, queries["remote_admissions"])),
                                 "bindings": int(psql(db_a, queries["remote_bindings"]))},
                        scoped_proxy_sockets, issue_a, issue_b, administrator, administrator_tokens)
        report = {"node_a": base_a, "node_b": base_b, "node_ids": [node_a, node_b], "thread_id": thread, "tasks": len(snapshot["tasks"]), "completion_messages": len(completion_messages(snapshot)), "external_effects": len(fixture.effects), "tool_requests": dict(fixture.requests), "provider_calls": dict(fixture.provider_calls), "recovered_run_id": recovered["id"], "sse_events": len(stream_events), "database_a": db_a, "database_b": db_b, "goal_entry": "dashboard" if args.dashboard else "api", "nats_outage_startup_and_recovery": "passed", "events_queued_during_outage": pending_events, "additional_plugins": plugin_runs}
        report.update(source=source, binary_sha256=binary_sha256, scoped_remote_execution=scoped)
        local_approvals.set()
        if args.dashboard:
            report["browser_scenarios"] = browser(["--grep", "@golden-path"])
        assert not approval_errors, approval_errors
        assert source == revision(), "Source changed while Golden Path was running"
        assert binary_sha256 == hashlib.sha256(pathlib.Path(args.binary).read_bytes()).hexdigest(), "Binary changed while Golden Path was running"
        (logs / "report.json").write_text(json.dumps(report, ensure_ascii=False, indent=2))
        print("Golden path passed:", json.dumps(report, ensure_ascii=False), flush=True)
        if args.keep:
            (ROOT / "private/e2e-ready.json").write_text(json.dumps(report))
            while True:
                time.sleep(1)
    finally:
        approval_stop.set()
        fixture.release_interrupted_effect.set()
        for child in children:
            if child.poll() is None:
                child.send_signal(signal.SIGTERM)
        for child in children:
            try:
                child.wait(timeout=10)
            except subprocess.TimeoutExpired:
                child.kill()
        nats_proxy.close()
        for proxy in browser_provider_proxies:
            proxy.close()
        keyless_upstreams.cleanup()
        fixture_server.shutdown()
        for file in files:
            file.close()
        for db in [db_a, db_b]:
            psql("aidash_a", f"DROP DATABASE IF EXISTS {db} WITH (FORCE)")
        (ROOT / "private/e2e-ready.json").unlink(missing_ok=True)
        issuer.__exit__(None, None, None)
        profile_directory.cleanup()


if __name__ == "__main__":
    main()
