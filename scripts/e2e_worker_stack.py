#!/usr/bin/env python3
"""Tiny release acceptance for the Tokio Worker stack. Run with --binary PATH/aidash."""

import argparse
import concurrent.futures
from pathlib import Path
import threading
import time

from acceptance_stack import PeerModel, Stack, only, say, tool_call, tool_results, wait_for

OVERRIDE = 32 * 1024 * 1024
PARTICIPANTS = 2
ANSWER = "Claim completed"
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


class StackModel(PeerModel):
    """Two participants that ask for one Work Claim at the same time. The one that gets it answers."""

    def __init__(self):
        super().__init__()
        self.names = iter(("first", "second"))
        self.together = threading.Barrier(PARTICIPANTS, timeout=30)
        self.granted = []

    def participant(self, messages):
        done = tool_results(messages)
        if not done:
            with self.lock:
                name = next(self.names)
            self.together.wait()
            return tool_call(name, "work_claim", {"resource_kind": "deliverable", "resource_key": "answer", "input_version": "1"})
        name = next(iter(done))
        claim = done[name]
        if claim.get("status") == "waiting" or f"{name}-submit" in done:
            return say("Nothing is left for me to do.")
        with self.lock:
            self.granted.append(claim["claim_id"])
        return tool_call(f"{name}-submit", "candidate_submit", {"goal_revision": 1, "answer_text": ANSWER})

    def judge(self, _):
        return say({"verdict": "accepted", "reason": "The answer is the one that the Goal asks for."})


def stack_environment(stack):
    """Two of Tokio's threads and two Slots, on the release's own stack size unless `stack` names another."""
    return {"TOKIO_WORKER_THREADS": "2", **({} if stack is None else {"RUST_MIN_STACK": str(stack)})}


def check_worker(worker, stack):
    assert worker.poll() is None, f"Worker {worker.pid} exited with {worker.returncode}"
    process = Path(f"/proc/{worker.pid}")
    if not process.is_dir():
        return
    setting = [entry for entry in (process / "environ").read_bytes().split(b"\0")
               if entry.startswith(b"RUST_MIN_STACK=")]
    assert setting == ([] if stack is None else [f"RUST_MIN_STACK={stack}".encode()])
    # The Worker may open as many files as its container allows (#780).
    soft, hard = only([line for line in (process / "limits").read_text().splitlines()
                       if line.startswith("Max open files")], "limit on open files").split()[3:5]
    assert soft == hard, f"{soft} of {hard} open files"
    # On Linux check for the two large anonymous stack allocations.
    # Completing the workload alone would also pass if the runtime
    # silently ignored the override and kept the release default.
    expected = stack or 8 * 1024 * 1024
    mappings = (process / "maps").read_text()
    count = stack_allocations(mappings, expected)
    if count < 2:
        count = stack_allocations(mappings, expected, read_thread_sps(process))
    assert count >= 2, f"expected at least two {expected}-byte stacks, found {count}"


def run(binary, stack):
    with StackModel() as model, Stack(binary, f"stack-{stack or 'default'}") as deployment:
        ann = deployment.person("ann")
        agent = deployment.agent(ann, model, "Peer", "Answer the Goal.")
        task = ann.api(f"/api/workspaces/{ann.workspace}/tasks", {
            "title": "parallel-claim", "request": "Return a short answer.",
            "agents": [{"agent_id": agent["id"], "agent_version": agent["version"]}],
            "initial_participants": PARTICIPANTS, "max_concurrency": PARTICIPANTS})
        path = f"/api/workspaces/{ann.workspace}/tasks/{task['id']}"
        worker = deployment.worker(model, PARTICIPANTS, **stack_environment(stack))

        def finished():
            model.check()
            assert worker.poll() is None, worker.log.read_text()[-4000:]
            now = ann.api(path)
            assert now["status"] not in ("stopped", "failed", "waiting_for_human"), now
            return now["status"] == "completed"
        wait_for(finished, label="the single winning claim")
        claim = only(ann.api(f"{path}/claims"), "Work Claim")
        assert model.granted == [claim["id"]], f"{model.granted} were granted, {claim} is recorded"
        candidate = only(ann.api(f"{path}/candidates"), "submission")
        assert candidate["submitter_run_id"] == claim["holder_run_id"], (candidate, claim)
        assert candidate["status"] == "accepted" and candidate["answer_text"] == ANSWER, candidate
        check_worker(worker, stack)
        print(f"Tiny E2E passed: worker={worker.pid} RUST_MIN_STACK={stack} claim={claim['id']} completions=1", flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", required=True)
    program = parser.parse_args().binary
    with concurrent.futures.ThreadPoolExecutor(max_workers=2) as pool:
        for scenario in [pool.submit(run, program, stack) for stack in (None, OVERRIDE)]:
            scenario.result()
