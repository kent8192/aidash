#!/usr/bin/env python3
"""E2E verification for #1732: stop a 3-item Work Queue Task Plan Card with 2 running.

Reuses the repository's Golden Path harness (`golden_path.py`, `tests/fixtures/compose.yaml`,
`oidc_fixture.py`, `administrator_fixture.py`, `workload_fixture.py`) with real Aidash
server + worker processes, PostgreSQL, NATS, and a deterministic OpenAI-compatible
model fixture.

Scenario:
1. Create a conducted Thread and apply a Task Plan with a 3-item Work Queue (`items`),
   capping `max_concurrency = 2` so 2 items run while the 3rd remains `pending`.
2. Wait until 2 items are `running` (2 Item Tasks + 2 Participant Tasks `RUNNING`, 2 live Runs)
   and 1 item is `pending`.
3. Stop the Card (`POST /api/tenants/{tenant}/flows/{root_task}/stop`, or `--stop-mode plan`).
4. Assert within 60 s:
   - Every Item Task and Participant Task is `CANCELLED`.
   - Every Item/Participant Run is in a terminal phase (`COMPLETED`, `FAILED`, `CANCELLED`).
   - All 3 queue items are `cancelled`.
   - The Task Plan entry reads `finished` (or `stopped`) ONLY AFTER all Tasks are
     `CANCELLED` and all Runs are terminal.
"""

import argparse
import collections
import http.server
import json
import os
import pathlib
import secrets
import signal
import subprocess
import sys
import tempfile
import threading
import time
import uuid

SCRIPTS_DIR = pathlib.Path(__file__).resolve().parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

import golden_path  # noqa: E402
import tool_call_approvals  # noqa: E402
from administrator_fixture import administrator_identity, issue_administrator  # noqa: E402
from oidc_fixture import IdentityProvider, oidc_environment, tenant_administrator  # noqa: E402
from workload_fixture import issuer_environment, prepare_services  # noqa: E402

ROOT = SCRIPTS_DIR.parent
FEEDER_READY_PROMPT = "Ready to enqueue 3 items for #1732 E2E?"
WORKER_HOLD_PROMPT = "Hold queue item open until Card stop"
QUEUE_ITEMS = [
    {"item_id": "item-1", "instruction": "Process item 1"},
    {"item_id": "item-2", "instruction": "Process item 2"},
    {"item_id": "item-3", "instruction": "Process item 3"},
]
WORKER_TITLES = {f"items/{item['item_id']}/worker" for item in QUEUE_ITEMS}
TERMINAL_PHASES = {"COMPLETED", "FAILED", "CANCELLED"}
ENTRY_SETTLED_EXECUTIONS = {"finished", "stopped"}


def build_task_plan(revision=0):
    """Build a Task Plan applying a single entry `batch` with a 3-item-capable Work Queue."""
    topology = {
        "participants": [
            {"id": "feeder", "agent": "researcher@1.0.0", "why": "Enqueues the 3-item wave"},
            {"id": "worker", "agent": "researcher@1.0.0", "why": "Processes one queue item"},
            {"id": "collector", "agent": "researcher@1.0.0", "why": "Collects finished items"},
        ],
        "threads": [
            {
                "id": "feed",
                "participants": ["feeder", "worker"],
                "writers": ["feeder", "worker"],
                "ask": [],
                "pass": [["feeder", "worker"]],
                "why": "Feeder hands queued items to worker",
            },
            {
                "id": "collect",
                "participants": ["worker", "collector"],
                "writers": ["worker", "collector"],
                "ask": [],
                "pass": [["worker", "collector"]],
                "why": "Worker passes finished items to collector",
            },
        ],
        "load_balancing": [
            {
                "queue": "items",
                "members": ["worker"],
                "completion_criteria": "Process one queued item.",
                "why": "Run each item independently with bounded concurrency",
            }
        ],
        "entry_points": ["feeder"],
        "exit_points": ["collector"],
        "why_entry_exit": "Feeder submits the wave and collector gathers results",
    }
    return {
        "revision": revision,
        "operations": [
            {
                "operation": "append",
                "task": {
                    "id": "batch",
                    "deliverable": "Process all 3 queued items",
                    "completion_criteria": "Every item is processed and returned.",
                    "dependencies": [],
                    "topology": topology,
                },
            }
        ],
    }


def build_plan_stop(revision=1):
    """Build a Task Plan Stop operation for the `batch` entry."""
    return {
        "revision": revision,
        "operations": [
            {
                "operation": "stop",
                "id": "batch",
                "reason": "E2E Card stop with 2 of 3 items running",
            }
        ],
    }


class WorkQueueStopFixture:
    """Deterministic OpenAI/Anthropic-compatible model fixture for the #1732 E2E scenario."""

    def __init__(self):
        self.calls = collections.Counter()
        self.stop_plan_requested = threading.Event()
        self.lock = threading.Lock()

    def infer(self, body):
        current, history = golden_path.native_run_context(body)
        agent_id = current["identity"]["agent_id"]
        # The host titles team Tasks with the seat ID and queue Participants
        # with queue/item/seat. Descriptions can quote every seat in the team.
        title = current["task"].get("title")
        tools = [event["call"]["name"] for event in history]
        calls = []
        text = ""

        def call(name, arguments):
            calls.append({"id": f"call-{len(calls)}", "name": name, "arguments": arguments})

        with self.lock:
            self.calls[agent_id] += 1

        if agent_id == "aidash.conductor":
            if "goal_propose" not in tools:
                call("goal_propose", {"goal": "Process all 3 queued items."})
            elif "task_plan_apply" not in tools:
                call("task_plan_apply", {"document": json.dumps(build_task_plan(revision=0))})
            elif self.stop_plan_requested.is_set() and tools.count("task_plan_apply") < 2:
                call("task_plan_apply", {"document": json.dumps(build_plan_stop(revision=1))})
            else:
                text = "Task Plan applied; waiting for Work Queue items."
        elif agent_id == "researcher" and title == "feeder":
            if "human_request" not in tools:
                call("human_request", {"kind": "QUESTION", "prompt": FEEDER_READY_PROMPT})
            elif "queue_enqueue" not in tools:
                call("queue_enqueue", {"queue": "items", "final": True, "items": QUEUE_ITEMS})
            else:
                text = "Enqueued 3 items into queue items."
        elif agent_id == "researcher" and title in WORKER_TITLES:
            if "human_request" not in tools:
                call("human_request", {"kind": "QUESTION", "prompt": WORKER_HOLD_PROMPT})
            else:
                text = "Worker item finished."
        else:
            text = "Participant completed."

        calls = golden_path.load_first(body, history, calls)
        if "system" in body:
            content = ([{"type": "text", "text": text}] if text else []) + [
                {"type": "tool_use", "id": c["id"], "name": c["name"], "input": c["arguments"]}
                for c in calls
            ]
            return {
                "id": "fixture-message",
                "type": "message",
                "role": "assistant",
                "model": body["model"],
                "content": content,
                "stop_reason": "tool_use" if calls else "end_turn",
                "usage": {"input_tokens": 100, "output_tokens": 40},
            }
        message = {"role": "assistant", "content": text or None}
        if calls:
            message["tool_calls"] = [
                {
                    "id": c["id"],
                    "type": "function",
                    "function": {"name": c["name"], "arguments": json.dumps(c["arguments"])},
                }
                for c in calls
            ]
        return {
            "choices": [
                {
                    "index": 0,
                    "finish_reason": "tool_calls" if calls else "stop",
                    "message": message,
                }
            ],
            "usage": {"prompt_tokens": 100, "completion_tokens": 40},
        }

    def handler(self):
        fixture = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *_args):
                pass

            def do_POST(self):
                body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                payload = json.dumps(fixture.infer(body)).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(payload)))
                self.end_headers()
                self.wfile.write(payload)

        return Handler


def query_subnode_work_queue_rows(psql, database, subnode_id):
    """Return (tasks, runs) for every Item Task and Participant Task of `subnode_id`.

    Item Tasks come from the Journal's item projection: an Item Task does not
    live in the Subnode's own Thread, so `tasks.thread_id` cannot find it.
    """
    task_sql = (
        "SELECT tk.id, tk.title, tk.status::text, (tk.id = tk.work_queue_item_task_id)::text "
        "FROM tasks tk "
        "WHERE tk.work_queue_item_task_id IN ("
        f"  SELECT child_task FROM subnode_journal_items WHERE subnode = '{subnode_id}' AND child_task IS NOT NULL"
        ") ORDER BY tk.created_at, tk.id"
    )
    run_sql = (
        "SELECT r.id, r.task_id, r.phase::text, r.control::text "
        "FROM task_executions r "
        "WHERE r.task_id IN ("
        "  SELECT id FROM tasks WHERE work_queue_item_task_id IN ("
        f"    SELECT child_task FROM subnode_journal_items WHERE subnode = '{subnode_id}' AND child_task IS NOT NULL"
        "  )"
        ") ORDER BY r.created_at, r.id"
    )
    tasks = []
    for line in psql(database, task_sql).splitlines():
        if not line.strip():
            continue
        tid, title, status, is_item = line.split("|", 3)
        tasks.append(
            {
                "id": tid,
                "title": title,
                "status": status,
                "kind": "item" if is_item == "true" else "participant",
            }
        )
    runs = []
    for line in psql(database, run_sql).splitlines():
        if not line.strip():
            continue
        rid, tid, phase, control = line.split("|", 3)
        runs.append({"id": rid, "task_id": tid, "phase": phase, "control": control})
    return tasks, runs


def assert_settled_ordering(execution, tasks, runs):
    """Enforce that the plan entry reads settled only after all Tasks are CANCELLED and Runs terminal."""
    non_cancelled = [t for t in tasks if t["status"] != "CANCELLED"]
    non_terminal_runs = [r for r in runs if r["phase"] not in TERMINAL_PHASES]
    if execution in ENTRY_SETTLED_EXECUTIONS and (non_cancelled or non_terminal_runs):
        raise AssertionError(
            f"Task Plan entry read {execution!r} prematurely while tasks={non_cancelled} "
            f"or runs={non_terminal_runs} were still live"
        )
    return not non_cancelled and not non_terminal_runs and execution in ENTRY_SETTLED_EXECUTIONS


def run_scenario(args, run_id, psql, workload_root, database_port, nats_port, *, stack_case=None):
    binary = pathlib.Path(args.binary).resolve()
    manage = binary.parent / "manage"
    if not binary.exists():
        raise FileNotFoundError(f"Aidash binary not found: {binary}")
    if not manage.exists():
        raise FileNotFoundError(f"Aidash manage binary not found: {manage}")

    db = f"aidash_wq_stop_{run_id}"
    node_id = f"aidash://wq-stop-{run_id}"
    port = int(os.environ.get("AIDASH_E2E_PORT", "18082"))
    base = f"http://127.0.0.1:{port}"
    logs = ROOT / "private" / ("acceptance" if stack_case else "e2e-wq-stop")
    logs.mkdir(parents=True, exist_ok=True)
    children = []
    files = []

    profile_dir = tempfile.TemporaryDirectory(prefix="aidash-wq-stop-")
    profile_root = pathlib.Path(profile_dir.name)
    web_dir = ROOT / "web/dist"
    if not web_dir.exists():
        web_dir = profile_root / "web-dist"
        web_dir.mkdir()
    profile_json = profile_root / "profile.json"
    profile_json.write_text(json.dumps({"admission": True, "storage": str(profile_root / "storage")}))
    workloads = {
        golden_path.OWNER_LOGIN: issuer_environment(workload_root, profile_root / "migration"),
        golden_path.SERVER_LOGIN: issuer_environment(workload_root, profile_root / "server"),
        golden_path.WORKER_LOGIN: {"AIDASH_WORKLOAD_DIR": str(workload_root / "worker")},
    }
    issuer = IdentityProvider(profile_root)
    issuer.__enter__()
    oidc_env = oidc_environment(issuer, f"https://127.0.0.1:{port}", idle_seconds=86400)
    cred_settings = profile_root / "provider-credentials.json"
    cred_settings.write_text(
        json.dumps(
            {
                "provider_credentials": {
                    "fingerprint_key": {"env": "AIDASH_PROVIDER_FINGERPRINT_KEY"},
                    "store": {
                        "kind": "postgres",
                        "master_key": {"env": "AIDASH_PROVIDER_STORE_MASTER_KEY"},
                    },
                }
            }
        )
    )
    cred_env = {
        "AIDASH_PROVIDER_CREDENTIAL_SETTINGS": str(cred_settings),
        "AIDASH_PROVIDER_FINGERPRINT_KEY": secrets.token_hex(32),
        "AIDASH_PROVIDER_STORE_MASTER_KEY": secrets.token_hex(32),
    }

    fixture = stack_case or WorkQueueStopFixture()
    fixture_server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), fixture.handler())
    threading.Thread(target=fixture_server.serve_forever, daemon=True).start()
    fixture_url = f"http://127.0.0.1:{fixture_server.server_port}"
    framework_key = secrets.token_hex(32)
    key_dir = [None]

    def node_env(login, keyed=True):
        env = {
            **os.environ,
            **workloads[login],
            **cred_env,
            **oidc_env,
            "DATABASE_URL": f"postgres://{login}@127.0.0.1:{database_port}/{db}?sslmode=verify-full",
            "NATS_URL": f"tls://127.0.0.1:{nats_port}",
            "AIDASH_DEPLOYMENT_ID": node_id,
            "AIDASH_ENDPOINT": base,
            "AIDASH_LISTEN": f"127.0.0.1:{port}",
            "REINHARDT_SECRET_KEY": framework_key,
            "AIDASH_WEB_DIR": str(web_dir),
            "AIDASH_KEYLESS_PRIVATE_ORIGINS": fixture_url,
            "AIDASH_API_RATE_BURST": "1000",
            "AIDASH_CAPABILITY_PROFILE": str(profile_json),
            "AIDASH_ACTIVATION_BOOTSTRAP": "true",
        }
        if keyed and key_dir[0] is not None:
            env["REINHARDT_SETTINGS_DIR"] = str(key_dir[0])
        if stack_case:
            stack_case.environment(env)
            env["REINHARDT_CORE__SECRET_KEY"] = framework_key
        return env

    def launch(mode):
        login = golden_path.WORKER_LOGIN if mode == "worker" else golden_path.SERVER_LOGIN
        log = open(logs / f"{db}-{mode}-{len(children)}.log", "w")
        files.append(log)
        child = subprocess.Popen([str(binary), mode], cwd=ROOT, env=node_env(login), stdout=log, stderr=log)
        children.append(child)
        return child

    approval_stop = threading.Event()
    approval_errors = []

    try:
        golden_path.provision(db, psql)
        key_dir[0] = golden_path.generate_deployment_key(
            str(binary),
            profile_root / "deployment-key",
            node_env(golden_path.OWNER_LOGIN, keyed=False),
            hosted_model_origins=[fixture_url],
        )
        with open(logs / f"{db}-migrate.log", "w") as log:
            subprocess.run(
                [str(binary), "migrate"],
                cwd=ROOT,
                env=node_env(golden_path.OWNER_LOGIN),
                stdout=log,
                stderr=log,
                check=True,
                timeout=600,
            )
        launch("server")
        golden_path.wait_for(lambda: golden_path.api_request(base, "/health"), label="Aidash server")

        server_env = node_env(golden_path.SERVER_LOGIN)
        identity = administrator_identity(lambda sql: psql(db, sql), server_env["AIDASH_OIDC_ISSUER"])
        admin_token = issue_administrator(manage, identity, server_env, ROOT)
        issue = golden_path.host_credential_issuer(manage, server_env)
        tenant, alice_cred = golden_path.tenant_subject(
            base,
            "wq-stop-e2e",
            "alice",
            issue,
            administrator_token=admin_token,
            agents=stack_case.subjects if stack_case else (),
            preserve_seeded_subjects=stack_case is None,
        )
        token = alice_cred["token"]
        if stack_case is None:
            admin = tenant_administrator(base, f"https://127.0.0.1:{port}", issuer, admin_token, tenant, "alice")
            node_name, _ = golden_path.default_node(base, tenant, token)

        model = golden_path.entity(
            "model",
            "fixture-model",
            {
                "provider": "openai_compatible",
                "model_id": "wq-stop-fixture",
                "endpoint": fixture_url + "/v1",
                "context_window": 256000,
                "provider_max_output_tokens": 4096,
                "modalities": ["text"],
                "cost": {"currency": "USD", "input_per_million": 0},
            },
        )
        if stack_case:
            return stack_case.run(base, tenant, token, model, launch)
        researcher = golden_path.entity(
            "agent",
            "researcher",
            {
                "model": {"id": "fixture-model", "version": "1.0.0"},
                "instructions": "Follow the queue/participant protocol.",
                "bindings": [],
                "remove_default": [],
            },
        )
        for entry in (model, researcher):
            golden_path.api_request(base, "/api/registry", entry, token=token)
        golden_path.approve(base, tenant, token, [model, researcher])

        status, model_saved = admin.call(
            "PUT",
            f"/api/tenants/{tenant}/conductor-model",
            {"task_model": {"model": {"id": "fixture-model", "version": "1.0.0"}}},
        )
        assert status == 200, f"setting conductor model failed: {status} {model_saved}"

        def approve_conductor_calls():
            while not approval_stop.wait(0.5):
                try:
                    for card in tool_call_approvals.pending(
                        lambda path: golden_path.api_request(base, path, token=token)
                    ):
                        if tool_call_approvals.call_name(card) in ("goal_propose", "task_plan_apply"):
                            tool_call_approvals.decide(
                                lambda path, body: golden_path.api_request(base, path, body, token=token),
                                card,
                                True,
                            )
                except OSError:
                    pass
                except Exception as error:
                    approval_errors.append(str(error))

        launch("worker")
        threading.Thread(target=approve_conductor_calls, daemon=True).start()

        opened = golden_path.api_request(
            base,
            "/api/threads",
            {"request": "Run a 3-item Work Queue Task Plan and stop with 2 running.", "node": node_name},
            token=token,
        )
        root_thread = opened["id"]
        root_task = opened["task"]["id"]
        print(f"Opened conducted thread={root_thread} root_task={root_task}", flush=True)

        def subnode_ready():
            topo = golden_path.api_request(base, f"/api/threads/{root_thread}/topology", token=token)
            cards = (topo.get("task_plan") or {}).get("cards") or {}
            return cards.get("batch")

        subnode = golden_path.wait_for(subnode_ready, timeout=120, label="Task Plan entry `batch` subnode")
        print(f"Task Plan entry `batch` started subnode={subnode}", flush=True)

        def feeder_question():
            for req in golden_path.page_items(base, "/api/human-requests", token):
                if req.get("response") is None and req.get("prompt") == FEEDER_READY_PROMPT:
                    return req
            return None

        feeder_req = golden_path.wait_for(feeder_question, timeout=120, label="feeder readiness question")
        status, limit_res = admin.call(
            "PUT",
            f"/api/threads/{subnode}/queues/items/limit",
            {
                "expected_revision": 0,
                "max_concurrency": 2,
                "why_limit": "Keep 2 of 3 items running when Card is stopped",
            },
        )
        assert status == 200, f"setting queue limit failed: {status} {limit_res}"
        golden_path.api_request(
            base,
            f"/api/human-requests/{feeder_req['id']}/answer",
            {"answer": "enqueue"},
            token=token,
        )
        print("Set queue limit max_concurrency=2 and released feeder to enqueue 3 items", flush=True)

        def two_running_one_pending():
            sub_topo = golden_path.api_request(base, f"/api/threads/{subnode}/topology", token=token)
            queues = sub_topo.get("work_queues") or []
            q = next((row for row in queues if row.get("queue") == "items"), None)
            if not q:
                print("observe: no `items` queue in subnode topology: " + json.dumps(queues)[:400], flush=True)
                return None
            tasks, runs = query_subnode_work_queue_rows(psql, db, subnode)
            print(
                "observe queue="
                + json.dumps({k: q.get(k) for k in ("total", "running", "pending", "completed", "failed", "cancelled")})
                + " tasks="
                + json.dumps(sorted((t["kind"], t["status"]) for t in tasks))
                + " runs="
                + json.dumps(sorted(r["phase"] for r in runs)),
                flush=True,
            )
            if q.get("total") == 3 and q.get("running") == 2 and q.get("pending") == 1:
                item_running = [t for t in tasks if t["kind"] == "item" and t["status"] == "RUNNING"]
                part_running = [t for t in tasks if t["kind"] == "participant" and t["status"] == "RUNNING"]
                live_runs = [r for r in runs if r["phase"] not in TERMINAL_PHASES]
                if len(item_running) == 2 and len(part_running) == 2 and len(live_runs) >= 2:
                    return (q, tasks, runs)
            return None

        q_before, tasks_before, runs_before = golden_path.wait_for(
            two_running_one_pending,
            timeout=120,
            label="2 running items and 1 pending item",
        )
        root_topo_before = golden_path.api_request(base, f"/api/threads/{root_thread}/topology", token=token)
        entry_before = root_topo_before["task_plan"]["plan"]["entries"]["batch"]["execution"]
        assert entry_before == "running", f"Expected entry execution 'running', got {entry_before!r}"
        print(
            f"Before stop: queue={q_before['running']} running / {q_before['pending']} pending / "
            f"{q_before['total']} total; entry={entry_before}; tasks={len(tasks_before)}, runs={len(runs_before)}",
            flush=True,
        )

        # Stop the Card while 2 items are running and 1 is pending.
        stop_started = time.monotonic()
        if args.stop_mode == "flow":
            status, stop_res = admin.call("POST", f"/api/tenants/{tenant}/flows/{root_task}/stop")
            assert status == 200, f"stop flow failed: {status} {stop_res}"
        else:
            fixture.stop_plan_requested.set()
            conductor_run = golden_path.latest_task_run(base, root_task, token)
            assert conductor_run is not None, "Conductor Run missing for root Task"
            golden_path.api_request(
                base,
                f"/api/executions/{conductor_run['id']}/message",
                {"content": "Stop the batch Card now."},
                token=token,
            )
        print(f"Issued Card stop ({args.stop_mode}); verifying 60 s settle invariant...", flush=True)

        deadline = stop_started + args.stop_timeout
        observed_executions = []
        final_state = None
        while time.monotonic() < deadline:
            root_topo = golden_path.api_request(base, f"/api/threads/{root_thread}/topology", token=token)
            sub_topo = golden_path.api_request(base, f"/api/threads/{subnode}/topology", token=token)
            entry_exec = root_topo["task_plan"]["plan"]["entries"]["batch"]["execution"]
            tasks, runs = query_subnode_work_queue_rows(psql, db, subnode)
            if not observed_executions or observed_executions[-1] != entry_exec:
                observed_executions.append(entry_exec)
            settled = assert_settled_ordering(entry_exec, tasks, runs)
            q_now = next((row for row in (sub_topo.get("work_queues") or []) if row.get("queue") == "items"), {})
            if settled and q_now.get("cancelled") == 3 and q_now.get("running") == 0 and q_now.get("pending") == 0:
                final_state = (time.monotonic() - stop_started, entry_exec, q_now, tasks, runs)
                break
            time.sleep(0.25)

        if final_state is None:
            root_topo = golden_path.api_request(base, f"/api/threads/{root_thread}/topology", token=token)
            sub_topo = golden_path.api_request(base, f"/api/threads/{subnode}/topology", token=token)
            tasks, runs = query_subnode_work_queue_rows(psql, db, subnode)
            raise AssertionError(
                f"Timed out after {args.stop_timeout}s waiting for Work Queue stop settle.\n"
                f"entry_execution={root_topo['task_plan']['plan']['entries']['batch']['execution']!r}\n"
                f"observed_executions={observed_executions}\n"
                f"work_queues={sub_topo.get('work_queues')}\n"
                f"tasks={tasks}\nruns={runs}"
            )

        elapsed, entry_exec, q_now, tasks, runs = final_state
        assert not approval_errors, f"approval errors: {approval_errors}"
        report = {
            "passed": True,
            "stop_mode": args.stop_mode,
            "elapsed_seconds": round(elapsed, 3),
            "observed_executions": observed_executions,
            "final_entry_execution": entry_exec,
            "work_queue": {
                "total": q_now.get("total"),
                "running": q_now.get("running"),
                "pending": q_now.get("pending"),
                "cancelled": q_now.get("cancelled"),
            },
            "item_tasks": [t for t in tasks if t["kind"] == "item"],
            "participant_tasks": [t for t in tasks if t["kind"] == "participant"],
            "runs": runs,
        }
        (logs / "report.json").write_text(json.dumps(report, indent=2) + "\n")
        print("E2E passed:", json.dumps(report, indent=2), flush=True)
        if args.keep:
            print(f"Keeping stack running at {base} (Ctrl-C to exit)", flush=True)
            while True:
                time.sleep(1)
    finally:
        approval_stop.set()
        for child in children:
            if child.poll() is None:
                child.send_signal(signal.SIGTERM)
        for child in children:
            try:
                child.wait(timeout=10)
            except subprocess.TimeoutExpired:
                child.kill()
        fixture_server.shutdown()
        for f in files:
            f.close()
        psql("aidash_a", f"DROP DATABASE IF EXISTS {db} WITH (FORCE)")
        issuer.__exit__(None, None, None)
        profile_dir.cleanup()


def main(argv=None, *, stack_cases=None):
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--binary", required=stack_cases is not None,
                        default=os.environ.get("AIDASH_BINARY", "target/debug/aidash"))
    parser.add_argument("--stop-timeout", type=float, default=60.0)
    parser.add_argument("--stop-mode", choices=("flow", "plan"), default="flow")
    parser.add_argument("--keep", action="store_true")
    args = parser.parse_args(argv)

    run_id = uuid.uuid4().hex[:12]
    with tempfile.TemporaryDirectory(prefix="aidash-wq-stop-pki-") as tmp:
        workload_root = pathlib.Path(tmp).resolve()
        prepare_services(workload_root, workers=True)
        environment = {
            **os.environ,
            "AIDASH_TEST_PKI": str(workload_root),
            "AIDASH_POSTGRES_PORT": os.environ.get("AIDASH_POSTGRES_PORT", "0"),
            "AIDASH_NATS_PORT": os.environ.get("AIDASH_NATS_PORT", "0"),
            "AIDASH_FIXTURE_DATABASE": "aidash_a",
        }
        compose = [
            "docker",
            "compose",
            "-f",
            str(ROOT / "tests/fixtures/compose.yaml"),
            "-p",
            f"aidash-wq-stop-{run_id}",
        ]

        def psql(database, query):
            return subprocess.check_output(
                [
                    *compose,
                    "exec",
                    "-T",
                    "postgres",
                    "psql",
                    "-U",
                    "aidash",
                    "-d",
                    database,
                    "-tA",
                    "-v",
                    "ON_ERROR_STOP=1",
                    "-c",
                    query,
                ],
                cwd=ROOT,
                env=environment,
                text=True,
            ).strip()

        def port(service, internal):
            addresses = subprocess.check_output(
                [*compose, "port", service, str(internal)],
                cwd=ROOT,
                env=environment,
                text=True,
            )
            return int(addresses.splitlines()[0].rsplit(":", 1)[1])

        try:
            subprocess.run(
                [*compose, "up", "--build", "-d", "--wait", "postgres", "nats"],
                cwd=ROOT,
                env=environment,
                check=True,
            )
            ports = port("postgres", 5432), port("nats", 4222)
            if stack_cases is None:
                run_scenario(args, run_id, psql, workload_root, *ports)
            else:
                def services():
                    ids = subprocess.check_output([*compose, "ps", "-q"], cwd=ROOT, env=environment, text=True).split()
                    assert len(ids) == 2, ids
                    status = subprocess.check_output(
                        ["docker", "inspect", "--format", "{{.Id}} {{.RestartCount}} {{.State.Running}}", *ids],
                        text=True,
                    ).splitlines()
                    assert all(row.endswith(" 0 true") for row in status), status
                    return sorted(status)

                initial = services()
                for case in stack_cases:
                    run_scenario(args, uuid.uuid4().hex[:12], psql, workload_root, *ports, stack_case=case)
                    assert services() == initial, "a fixture service was replaced"
        finally:
            subprocess.run([*compose, "down", "--volumes"], cwd=ROOT, env=environment, check=False)


if __name__ == "__main__":
    main()
