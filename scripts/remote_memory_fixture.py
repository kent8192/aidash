#!/usr/bin/env python3
"""Deterministic, in-cluster providers. Only synthetic acceptance data is captured."""
import json
import os
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

LOCK = threading.Condition()
STATE = {"hold_embedding": False, "hold_inference": False, "requests": [], "errors": [], "expected": {}}


def native_context(body):
    """Read the Task and current Home receipt from Native Chat envelopes."""
    task = receipt = None
    for message in body["messages"]:
        if message["role"] != "user":
            continue
        content = message["content"]
        parts = [{"type": "text", "text": content}] if isinstance(content, str) else content
        for part in parts:
            if part["type"] != "text":
                continue
            envelope = json.loads(part["text"])
            if envelope["source"] == "task":
                task = envelope["content"]
            elif envelope["source"] == "step":
                # A new step supersedes earlier receipts. The request envelope
                # can also supply volatile fields after the step in history.
                if envelope["provenance"]["scope"] == "step":
                    receipt = None
                if "semantic_memory" in envelope["content"]:
                    receipt = envelope["content"]["semantic_memory"]
    assert task is not None, "missing Native Task envelope"
    return task, receipt


class Handler(BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass

    def reply(self, status, value):
        body = json.dumps(value).encode()
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        try:
            self.wfile.write(body)
        except (BrokenPipeError, ConnectionResetError):
            pass  # Expected after killing a provider's caller.

    def do_GET(self):
        with LOCK:
            value = json.loads(json.dumps(STATE))
        self.reply(200, value)

    def do_POST(self):
        body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        if self.path == "/control":
            with LOCK:
                for key in ("hold_embedding", "hold_inference"):
                    if key in body:
                        STATE[key] = bool(body[key])
                if "expect" in body:
                    task_id, expected = body["expect"]["task"], body["expect"]["receipt"]
                    if task_id in STATE["expected"] and STATE["expected"][task_id] != expected:
                        return self.reply(409, {"error": "task expectation cannot be rebound"})
                    STATE["expected"][task_id] = expected
                LOCK.notify_all()
            return self.reply(200, {"ok": True})
        try:
            if self.path == "/v1/embeddings":
                with LOCK:
                    # A keyless embedding endpoint (ADR 0006): no environment
                    # key exists, so no caller credential may arrive here.
                    if self.headers.get("Authorization"):
                        STATE["requests"].append({"kind": "embedding_rejected"})
                        STATE["errors"].append("unexpected credential for a keyless embedding endpoint")
                        return self.reply(401, {"error": "unexpected credential for a keyless endpoint"})
                    STATE["requests"].append({"kind": "embedding", "keyless": True, "body": body})
                    LOCK.wait_for(lambda: not STATE["hold_embedding"], timeout=300)
                return self.reply(200, {"model": body["model"], "data": [{"index": 0, "embedding": [1.0, 0.0, 0.0]}],
                                        "usage": {"prompt_tokens": 1, "total_tokens": 1}})
            assert self.path == "/v1/chat/completions", self.path
            assert not self.headers.get("Authorization"), "subject/peer/provider credentials must not be forwarded to the unsigned model"
            task, semantic = native_context(body)
            with LOCK:
                expected = STATE["expected"].get(task["id"])
            assert expected is not None, "unregistered fixture task"
            parent = expected["kind"] == "parent"
            if parent:
                assert task["title"] == "Generated origin", task
            else:
                assert semantic, "missing required Home receipt"
                assert semantic["home_node"] == self.server.home_node, semantic
                assert "DO NOT DISCLOSE" not in json.dumps(semantic), semantic
                assert expected["executor"].startswith(self.server.executor_node + "/agents/"), expected
                for key in ("executor", "thread_id", "grant_id", "admission_id"):
                    assert semantic[key] == expected[key], (key, semantic)
                assert semantic["result"]["thread_id"] == expected["thread_id"], semantic
                matches = semantic["result"]["matches"]
                entries = {entry["entry_id"]: entry for entry in expected["entries"]}
                assert len(semantic["sources"]) == len(matches) == len(entries), semantic
                reads = {(item["entry_id"], item["revision"]) for item in semantic["sources"]}
                authoritative = {(item["entry_id"], item["revision"]) for item in entries.values()}
                assert reads == authoritative, semantic
                assert {(item["entry_id"], item["revision"]) for item in matches} == authoritative, semantic
                for item in matches:
                    entry = entries[item["entry_id"]]
                    assert item["agent"] == entry["agent"] and entry["marker"] in item["text"], semantic
            # Every Agent is deferred@1 (ADR 0250): `task_create` can be called only
            # in a request after the one that loaded it. `human_request` is mandatory.
            offered = {tool["function"]["name"] for tool in body.get("tools", [])}
            with LOCK:
                own = [r["kind"] for r in STATE["requests"] if r.get("task") == task["id"]]
                previous = own.count("parent")
                load = parent and previous == 0 and "capability_load" in offered and "task_create" not in offered
                assert not load or "load" not in own, "task_create is still not offered after its load"
                STATE["requests"].append({"kind": "load" if load else "parent" if parent else "inference", "task": task["id"], "body": body})
                if not parent:
                    LOCK.wait_for(lambda: not STATE["hold_inference"], timeout=300)
            if parent:
                if load:
                    name, arguments = "capability_load", {"alias": "task_create"}
                elif previous == 0:
                    name, arguments = "task_create", {"title": "Generated remote research", "description": "Find the relevant non-keyword archive marker", "requirements": {}}
                else:
                    name, arguments = "human_request", {"kind": "INFORMATION_REQUEST", "prompt": "Wait while the foreign child completes"}
                message = {"role": "assistant", "content": None, "tool_calls": [{"id": "load" if load else f"parent-{previous}", "type": "function", "function": {"name": name, "arguments": json.dumps(arguments)}}]}
            else:
                message = {"role": "assistant", "content": "Remote result: ochre falcon from the approved Home receipt."}
            self.reply(200, {"choices": [{"index": 0, "finish_reason": "tool_calls" if parent else "stop", "message": message}],
                             "usage": {"prompt_tokens": 1, "completion_tokens": 1}})
        except Exception as error:
            with LOCK:
                STATE["errors"].append(f"{type(error).__name__}: {error}")
            self.reply(400, {"error": "acceptance assertion failed"})


def serve(handler=Handler):
    home = os.environ["AIDASH_FIXTURE_HOME_NODE"]
    executor = os.environ["AIDASH_FIXTURE_EXECUTOR_NODE"]
    server = ThreadingHTTPServer(("0.0.0.0", 8080), handler)
    server.home_node, server.executor_node = home, executor
    server.serve_forever()


if __name__ == "__main__":
    serve()
