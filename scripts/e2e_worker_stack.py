#!/usr/bin/env python3
"""Tiny release acceptance for the Tokio Worker stack. Run with --binary PATH/aidash."""

import concurrent.futures
import json
import os
from pathlib import Path
import threading
import time
import urllib.error
import uuid

import golden_path as gp
import tool_call_approvals

OVERRIDE = 32 * 1024 * 1024
AGENTS = ("sender", "reader", "coordinator", "researcher")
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
    """Serve a single answer for each claim and a local delegated research Task."""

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
        # Completing both workloads alone would also pass if the runtime
        # silently ignored the override and kept the release default.
        expected = self.stack or 8 * 1024 * 1024
        mappings = (process / "maps").read_text()
        count = stack_allocations(mappings, expected)
        if count < 2:
            count = stack_allocations(mappings, expected, read_thread_sps(process))
        assert count >= 2, f"expected at least two {expected}-byte stacks, found {count}"

    def infer(self, body):
        current, history = gp.native_run_context(body)
        agent = current["identity"]["agent_id"]
        with self.lock:
            self.provider_calls[agent] += 1
        tools = {event["call"]["name"]: event["result"] for event in history}
        text = "Claim completed"
        calls = []
        if agent == "researcher":
            text = "Observation from north"
        elif agent == "coordinator":
            text = None
            if "task_create" not in tools:
                name = "task_create"
                arguments = {
                    "title": "north",
                    "description": "Return your observation for north.",
                    "requirements": {"capability": "web.search", "language": "ja"},
                }
            elif "task_delegate" not in tools:
                name = "task_delegate"
                arguments = {
                    "task_id": tools["task_create"]["id"],
                    "node_id": self.node_a,
                    "agent": {"id": "researcher", "version": "1.0.0"},
                }
            elif any(t["id"] == tools["task_create"]["id"] and t["status"] == "COMPLETED"
                     for t in current["thread"]["tasks"]):
                text = "Observation received"
            else:
                name, arguments = "task_wait", {"seconds": 2}
            if text is None:
                calls = gp.load_first(body, history, [{"id": str(uuid.uuid4()), "name": name, "arguments": arguments}])
        message = {"role": "assistant", "content": text}
        if calls:
            message["tool_calls"] = [{"id": call["id"], "type": "function",
                                      "function": {"name": call["name"], "arguments": json.dumps(call["arguments"])}}
                                     for call in calls]
        return {"choices": [{"index": 0, "message": message, "finish_reason": "tool_calls" if calls else "stop"}],
                "usage": {"prompt_tokens": 120, "completion_tokens": 50}}

    def run(self, base, tenant, token, model, launch):
        node, self.node_a = gp.default_node(base, tenant, token)
        entries = [model]
        for name in AGENTS:
            entries.append(gp.entity("agent", name, {
                "model": {"id": model["id"], "version": model["version"]},
                "instructions": "Complete the assigned task.", "bindings": [], "remove_default": [],
            }, capability="task.coordinate" if name == "coordinator" else "web.search"))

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

        contenders = ["sender", "reader"]
        with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
            won = list(pool.map(claim, contenders))
        assert sum(won) == 1, won
        winner = contenders[won.index(True)]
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
        parent = gp.open_agent_thread(base, token, node, "Briefing", "Delegate a research task.", "coordinator")

        def delegated():
            for card in tool_call_approvals.pending(api):
                assert tool_call_approvals.call_name(card) in ("task_create", "task_delegate", "task_wait")
                tool_call_approvals.decide(api, card, True)
            return finished(parent["task"]["id"])

        gp.wait_for(delegated, timeout=300, label="coordinator after delegated child")
        snapshot = api(f"/api/threads/{parent['id']}")
        child, = [t for t in snapshot["tasks"] if t["parent_id"] == parent["task"]["id"]]
        assert child["status"] == "COMPLETED"
        research = gp.wait_for(lambda: finished(child["id"]), label="delegated child")
        assert research["agent_id"] == "researcher"
        assert [m["content"] for m in gp.completion_messages(snapshot)
                if m["completion"]["task_id"] == child["id"]] == ["Observation from north"]
        assert sum(self.provider_calls[name] for name in contenders) == 1, self.provider_calls
        self.check_worker(worker)
        print(f"Tiny E2E passed: worker={worker.pid} RUST_MIN_STACK={self.stack} "
              f"claim={run['id']} calls=1 completions=1 child={research['id']}", flush=True)


if __name__ == "__main__":
    import e2e_work_queue_stop_settle

    os.environ.pop("RUST_MIN_STACK", None)
    e2e_work_queue_stop_settle.main(stack_cases=[StackFixture(None), StackFixture(OVERRIDE)])
