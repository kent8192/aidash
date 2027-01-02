"""What the scripted ACP agents of these tests share. Each test adds a script."""

import json
import os
import subprocess
import sys
import traceback
from pathlib import Path

HOME = Path(os.environ["HOME"])
POD = HOME.parent
CONTEXT = POD / "context"
SESSION = "session-1"


def leave(kind, value, trace):
    """The harness's stderr is dropped, so a failure is left where the test looks."""
    text = "".join(traceback.format_exception(kind, value, trace))
    (POD / "agent-failure").write_text(text)


sys.excepthook = leave
(POD / "agent-started").touch()


def send(message):
    print(json.dumps({"jsonrpc": "2.0", **message}), flush=True)


def receive(method):
    message = json.loads(input())
    assert message.get("method") == method, message
    return message


def reply(request, result):
    send({"id": request["id"], "result": result})


def options(**current):
    """The session's select options, each with its current value and another one."""
    return {"configOptions": [{
        "id": name, "name": name, "category": name, "type": "select", "currentValue": value,
        "options": [{"value": choice, "name": choice} for choice in (value, "default")],
    } for name, value in current.items()]}


def begin(opening="session/new"):
    """Answer the client up to its prompt. Return the MCP servers and the prompt."""
    reply(receive("initialize"), {
        "protocolVersion": 1,
        "agentCapabilities": {"sessionCapabilities": {"resume": {}}},
        "agentInfo": {"name": "fixture", "version": "1.2.3"},
    })
    auth = receive("authenticate")
    assert auth["params"]["methodId"] == "gateway"
    reply(auth, {})
    session = receive(opening)
    reply(session, {"sessionId": SESSION, **options(model="gemini", mode="auto")})
    # The client wants the mode in which it is asked for permission.
    mode = receive("session/set_config_option")
    assert mode["params"]["configId"] == "mode", mode
    assert mode["params"]["value"] == "default", mode
    reply(mode, options(model="gemini", mode="default"))
    return session["params"]["mcpServers"], receive("session/prompt")


def update(**fields):
    send({"method": "session/update", "params": {"sessionId": SESSION, "update": fields}})


def end(prompt, reason="end_turn"):
    reply(prompt, {"stopReason": reason})
    sys.stdin.read()


def ask(kind, path):
    """Ask the client for permission and return its choice."""
    send({"id": "ask", "method": "session/request_permission", "params": {
        "sessionId": SESSION,
        "toolCall": {
            "toolCallId": f"{kind} {path}",
            "title": f"{kind} {path}",
            "kind": kind,
            "locations": [{"path": str(path)}],
        },
        "options": [
            {"optionId": "allow", "name": "Allow", "kind": "allow_once"},
            {"optionId": "reject", "name": "Reject", "kind": "reject_once"},
        ],
    }})
    return json.loads(input())["result"]["outcome"]["optionId"]


def document(name):
    """What a document in /context says."""
    envelope = json.loads((CONTEXT / name).read_text())
    assert envelope["trust"] == "data", envelope
    return envelope["content"]


class Mcp:
    """A client of a stdio MCP server that the session named."""

    def __init__(self, server):
        given = {variable["name"]: variable["value"] for variable in server["env"]}
        self.process = subprocess.Popen(
            [server["command"], *server["args"]],
            env={**os.environ, **given},
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            text=True,
        )
        self.last = 0
        answer = self.request("initialize", {
            "protocolVersion": "2025-11-25",
            "capabilities": {},
            "clientInfo": {"name": "fixture", "version": "1.2.3"},
        })
        assert answer["protocolVersion"] == "2025-11-25", answer
        self.write({"method": "notifications/initialized"})

    def write(self, message):
        line = json.dumps({"jsonrpc": "2.0", **message})
        print(line, file=self.process.stdin, flush=True)

    def request(self, method, params):
        self.last += 1
        self.write({"id": self.last, "method": method, "params": params})
        answer = json.loads(self.process.stdout.readline())
        assert answer["id"] == self.last, answer
        return answer["result"]

    def tools(self):
        return {tool["name"] for tool in self.request("tools/list", {})["tools"]}

    def call(self, tool, **arguments):
        """Return the call's result and the blocks after it."""
        answer = self.request("tools/call", {"name": tool, "arguments": arguments})
        first, *others = [block["text"] for block in answer["content"]]
        envelope = json.loads(first)
        assert envelope["trust"] == "data", envelope
        return envelope["content"], others

    def close(self):
        self.process.stdin.close()
        assert self.process.wait(10) == 0
