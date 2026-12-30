#!/usr/bin/env python3
"""Tiny release acceptance for the Tokio Worker stack. Run with --binary PATH/aidash."""

import argparse
import concurrent.futures
import http.server
import json
import os
from pathlib import Path
import secrets
import signal
import subprocess
import tempfile
import threading
import time
import urllib.error

import golden_path as gp
from administrator_fixture import administrator_identity, issue_administrator
from oidc_fixture import IdentityProvider, oidc_environment
from workload_fixture import issuer_environment

OVERRIDE = 32 * 1024 * 1024
AGENTS = ("sender", "reader")
STACK_TOLERANCE = 65536
MERGED_SPAN_TOLERANCE = 262144


def read_thread_sps(process):
    task_dir = process / "task"
    if not task_dir.is_dir():
        return []
    sps = []
    for _ in range(20):
        sps = []
        running = False
        for entry in task_dir.iterdir():
            try:
                tokens = (entry / "syscall").read_text().split()
            except OSError:
                continue
            if not tokens:
                continue
            if tokens[0] == "running":
                running = True
                continue
            if len(tokens) >= 2:
                try:
                    sps.append(int(tokens[-2], 16))
                except ValueError:
                    continue
        if not running and sps:
            break
        time.sleep(0.05)
    return sps


def stack_allocations(mappings, size, thread_sps=None):
    regions = []
    standalone = 0
    for line in mappings.splitlines():
        region = line.split()
        if len(region) < 5 or region[1] != "rw-p" or region[4] != "0":
            continue
        start, end = (int(bound, 16) for bound in region[0].split("-"))
        regions.append((start, end))
        # A mapping may include TLS or omit the guard page itself.
        if abs((end - start) - size) <= STACK_TOLERANCE:
            standalone += 1
    if standalone >= 2 or not thread_sps:
        return standalone
    # Linux 6.13+ with glibc 2.42+ installs stack guard pages with
    # MADV_GUARD_INSTALL (VmFlags: gu) instead of PROT_NONE, so the kernel
    # merges adjacent anonymous rw-p thread stacks into one VMA. Recover each
    # thread's stack span from sorted stack pointers inside the enclosing VMA.
    merged = 0
    for start, end in regions:
        inside = sorted(sp for sp in thread_sps if start <= sp < end)
        if not inside:
            continue
        if len(inside) == 1:
            if abs((end - start) - size) <= STACK_TOLERANCE:
                merged += 1
            continue
        adjacent = 0
        for lower, upper in zip(inside, inside[1:]):
            if abs((upper - lower) - size) <= MERGED_SPAN_TOLERANCE:
                adjacent += 1
        base_span = inside[0] - start
        base_matches = abs(base_span - size) <= MERGED_SPAN_TOLERANCE or (
            adjacent >= 1 and base_span >= size - MERGED_SPAN_TOLERANCE
        )
        merged += adjacent + (1 if base_matches else 0)
    return max(standalone, merged)


class StackFixture(gp.Fixture):
    """Serve a single answer for the Agent that wins the claim."""

    subjects = tuple(f"{name}@1.0.0" for name in AGENTS)

    def __init__(self, stack):
        super().__init__()
        self.stack = stack

    def environment(self, env):
        env.update(TOKIO_WORKER_THREADS="2", AIDASH_WORKER_SLOTS="2")
        env.pop("RUST_MIN_STACK", None)
        if self.stack is not None:
            env["RUST_MIN_STACK"] = str(self.stack)

    def check_worker(self, worker):
        assert worker.poll() is None, f"Worker {worker.pid} exited with {worker.returncode}"
        process = Path(f"/proc/{worker.pid}")
        if not process.is_dir():
            return
        stack = [entry for entry in (process / "environ").read_bytes().split(b"\0")
                 if entry.startswith(b"RUST_MIN_STACK=")]
        assert stack == ([] if self.stack is None else [f"RUST_MIN_STACK={self.stack}".encode()])
        # On Linux check for the two large anonymous stack allocations.
        # Completing the workload alone would also pass if the runtime
        # silently ignored the override and kept the release default.
        expected = self.stack or 8 * 1024 * 1024
        mappings = (process / "maps").read_text()
        count = stack_allocations(mappings, expected)
        if count < 2:
            count = stack_allocations(mappings, expected, read_thread_sps(process))
        assert count >= 2, f"expected at least two {expected}-byte stacks, found {count}"

    def infer(self, body):
        current, _ = gp.native_run_context(body)
        agent = current["identity"]["agent_id"]
        with self.lock:
            self.provider_calls[agent] += 1
        message = {"role": "assistant", "content": "Claim completed"}
        return {"choices": [{"index": 0, "message": message, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 120, "completion_tokens": 50}}

    def run(self, base, tenant, token, model, launch):
        node, _ = gp.default_node(base, tenant, token)
        entries = [model]
        for name in AGENTS:
            entries.append(gp.entity("agent", name, {
                "model": {"id": model["id"], "version": model["version"]},
                "instructions": "Complete the assigned task.", "bindings": [], "remove_default": [],
            }))

        def api(path, body=None):
            return gp.api_request(base, path, body, token=token)

        for entry in entries:
            api("/api/registry", entry)
        gp.approve(base, tenant, token, entries)
        opened = api("/api/threads", {"title": "parallel-claim", "request": "Return a short answer.",
                                     "target_kind": "node", "target": {"id": node, "version": "1"}})
        task = opened["task"]
        ready = threading.Barrier(2, timeout=10)

        def claim(agent):
            ready.wait()
            try:
                api(f"/api/tasks/{task['id']}/claim", {
                    "revision": task["revision"], "agent": {"id": agent, "version": "1.0.0"},
                })
                return True
            except urllib.error.HTTPError as error:
                if error.code != 409:
                    raise
                return False

        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
            won = list(pool.map(claim, AGENTS))
        assert sum(won) == 1, won
        winner = AGENTS[won.index(True)]
        worker = launch("worker")

        def finished(task_id):
            assert worker.poll() is None, f"Worker {worker.pid} exited with {worker.returncode}"
            runs = gp.task_runs(base, task_id, token)
            assert len(runs) == 1, runs
            run = api(f"/api/executions/{runs[0]['id']}")["run"]
            assert run["phase"] not in ("FAILED", "CANCELLED"), run.get("causes")
            return run if run["phase"] == "COMPLETED" else None

        run = gp.wait_for(lambda: finished(task["id"]), label="single winning claim")
        assert run["agent_id"] == winner and self.provider_calls == {winner: 1}, self.provider_calls
        result = api(f"/api/threads/{opened['id']}")
        assert result["tasks"][0]["status"] == "COMPLETED"
        assert [m["content"] for m in gp.completion_messages(result)] == ["Claim completed"]
        self.check_worker(worker)
        print(f"Tiny E2E passed: worker={worker.pid} RUST_MIN_STACK={self.stack} "
              f"claim={run['id']} calls=1 completions=1", flush=True)

    def run_scenario(self, args, run_id, psql, workload_root, database_port, nats_port):
        binary = Path(args.binary).resolve()
        manage = binary.parent / "manage"
        if not binary.exists():
            raise FileNotFoundError(f"Aidash binary not found: {binary}")
        if not manage.exists():
            raise FileNotFoundError(f"Aidash manage binary not found: {manage}")

        db = f"aidash_stack_{run_id}"
        node_id = f"aidash://stack-{run_id}"
        port = int(os.environ.get("AIDASH_E2E_PORT", "18082"))
        base = f"http://127.0.0.1:{port}"
        logs = gp.ROOT / "private" / "acceptance"
        logs.mkdir(parents=True, exist_ok=True)
        children = []
        files = []

        profile_dir = tempfile.TemporaryDirectory(prefix="aidash-stack-")
        profile_root = Path(profile_dir.name)
        web_dir = gp.ROOT / "web/dist"
        if not web_dir.exists():
            web_dir = profile_root / "web-dist"
            web_dir.mkdir()
        profile_json = profile_root / "profile.json"
        profile_json.write_text(json.dumps({"admission": True, "storage": str(profile_root / "storage")}))
        workloads = {
            gp.OWNER_LOGIN: issuer_environment(workload_root, profile_root / "migration"),
            gp.SERVER_LOGIN: issuer_environment(workload_root, profile_root / "server"),
            gp.WORKER_LOGIN: {"AIDASH_WORKLOAD_DIR": str(workload_root / "worker")},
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

        fixture_server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), self.handler())
        threading.Thread(target=fixture_server.serve_forever, daemon=True).start()
        fixture_url = f"http://127.0.0.1:{fixture_server.server_port}"
        framework_key = secrets.token_hex(32)
        key_dir = None

        def node_env(login):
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
            if key_dir is not None:
                env["REINHARDT_SETTINGS_DIR"] = str(key_dir)
            self.environment(env)
            env["REINHARDT_CORE__SECRET_KEY"] = framework_key
            return env

        def launch(mode):
            login = gp.WORKER_LOGIN if mode == "worker" else gp.SERVER_LOGIN
            log = open(logs / f"{db}-{mode}-{len(children)}.log", "w")
            files.append(log)
            child = subprocess.Popen([str(binary), mode], cwd=gp.ROOT, env=node_env(login), stdout=log, stderr=log)
            children.append(child)
            return child

        try:
            gp.provision(db, psql)
            key_dir = gp.generate_deployment_key(
                str(binary),
                profile_root / "deployment-key",
                node_env(gp.OWNER_LOGIN),
                hosted_model_origins=[fixture_url],
            )
            with open(logs / f"{db}-migrate.log", "w") as log:
                subprocess.run(
                    [str(binary), "migrate"],
                    cwd=gp.ROOT,
                    env=node_env(gp.OWNER_LOGIN),
                    stdout=log,
                    stderr=log,
                    check=True,
                    timeout=600,
                )
            launch("server")
            gp.wait_for(lambda: gp.api_request(base, "/health"), label="Aidash server")

            server_env = node_env(gp.SERVER_LOGIN)
            identity = administrator_identity(lambda sql: psql(db, sql), server_env["AIDASH_OIDC_ISSUER"])
            admin_token = issue_administrator(manage, identity, server_env, gp.ROOT)
            issue = gp.host_credential_issuer(manage, server_env)
            tenant, alice_cred = gp.tenant_subject(
                base,
                "stack-e2e",
                "alice",
                issue,
                administrator_token=admin_token,
                agents=self.subjects,
            )
            token = alice_cred["token"]

            model = gp.entity(
                "model",
                "fixture-model",
                {
                    "provider": "openai_compatible",
                    "model_id": "stack-fixture",
                    "endpoint": fixture_url + "/v1",
                    "context_window": 256000,
                    "provider_max_output_tokens": 4096,
                    "modalities": ["text"],
                    "cost": {"currency": "USD", "input_per_million": 0},
                },
            )
            self.run(base, tenant, token, model, launch)
        finally:
            for child in children:
                if child.poll() is None:
                    child.send_signal(signal.SIGTERM)
            for child in children:
                try:
                    child.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    child.kill()
                    child.wait(timeout=10)
            fixture_server.shutdown()
            fixture_server.server_close()
            for f in files:
                f.close()
            psql("aidash_workspace", f"DROP DATABASE IF EXISTS {db} WITH (FORCE)")
            issuer.__exit__(None, None, None)
            profile_dir.cleanup()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True)
    os.environ.pop("RUST_MIN_STACK", None)
    gp.run_scenarios(parser.parse_args(), [StackFixture(None).run_scenario, StackFixture(OVERRIDE).run_scenario])
