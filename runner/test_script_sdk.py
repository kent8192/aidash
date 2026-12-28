"""Unit tests for the Python, TypeScript/Deno, and shell `aidash` Script SDK (#1657)."""

from __future__ import annotations

from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import io
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys
import tempfile
import threading
from typing import Any
import unittest
from unittest.mock import patch
from urllib.parse import parse_qs, urlparse

RUNNER_DIR = Path(__file__).resolve().parent
REPO_ROOT = RUNNER_DIR.parent
SDK_PYTHON_DIR = RUNNER_DIR / "sdk" / "python"
SDK_BIN = RUNNER_DIR / "sdk" / "bin" / "aidash"
SDK_TS_MOD = RUNNER_DIR / "sdk" / "ts" / "aidash" / "mod.ts"
SDK_TS_MAP = RUNNER_DIR / "sdk" / "ts" / "import_map.json"
SKILL_CONDITION_MD_NAME = "keeping-a-condition-true.md"
SKILL_EXAMPLES_MD = (
    REPO_ROOT
    / "crates"
    / "aidash-application"
    / "src"
    / "registry"
    / "system"
    / "skills"
    / "configuring-apps-and-scripts"
    / "examples.md"
)

if str(SDK_PYTHON_DIR) not in sys.path:
    sys.path.insert(0, str(SDK_PYTHON_DIR))

import aidash  # noqa: E402
from aidash.model import validate_json_schema  # noqa: E402

HAS_DENO = shutil.which("deno") is not None

# Exact static GraphQL contract mirrored from server/src/apps/collections/{graphql,app_api_script}.rs.
_SCRIPT_SCHEMA_CONTRACT: dict[str, dict[str, Any]] = {
    "scriptTool": {
        "op": "query",
        "required_args": {"node", "id", "version"},
        "allowed_args": {"node", "id", "version"},
        "allowed_fields": {
            "id",
            "version",
            "language",
            "replay",
            "declaredEffects",
            "pure",
            "inputSchema",
            "outputSchema",
            "image",
            "bundledApp",
            "dependencies",
            "tests",
        },
    },
    "callScriptTool": {
        "op": "mutation",
        "required_args": {"node", "toolRef", "input"},
        "allowed_args": {"node", "toolRef", "input", "idempotencyKey"},
        "allowed_fields": {
            "invocationId",
            "tool",
            "status",
            "deduplicated",
            "replay",
            "imageDigest",
            "output",
            "error",
            "logs",
        },
    },
    "generateWithModel": {
        "op": "mutation",
        "required_args": {"input"},
        "allowed_args": {"input"},
        "input_required": {"node", "model", "input"},
        "input_allowed": {
            "node",
            "model",
            "instructions",
            "input",
            "schema",
            "maxOutputTokens",
            "retryKey",
        },
        "allowed_fields": {
            "modelCallId",
            "model",
            "text",
            "structuredOutput",
            "inputTokens",
            "outputTokens",
        },
    },
    "runAgent": {
        "op": "mutation",
        "required_args": {"input"},
        "allowed_args": {"input", "timeoutSecs"},
        "input_required": {"node", "title", "prompt"},
        "input_allowed": {
            "node",
            "agent",
            "policyId",
            "reason",
            "draft",
            "title",
            "prompt",
            "outputSchema",
            "threadId",
            "idempotencyKey",
        },
        "allowed_fields": {
            "taskId",
            "runId",
            "status",
            "eventTopic",
            "eventKey",
            "output",
            "outputText",
            "topologyParticipantAdded",
        },
    },
    "startAgent": {
        "op": "mutation",
        "required_args": {"input"},
        "allowed_args": {"input"},
        "input_required": {"node", "title", "prompt", "eventKey"},
        "input_allowed": {
            "node",
            "agent",
            "policyId",
            "reason",
            "draft",
            "title",
            "prompt",
            "outputSchema",
            "eventKey",
            "threadId",
            "idempotencyKey",
        },
        "allowed_fields": {
            "taskId",
            "runId",
            "status",
            "eventTopic",
            "eventKey",
            "output",
            "outputText",
            "topologyParticipantAdded",
        },
    },
    "emitEvent": {
        "op": "mutation",
        "required_args": {"node", "topic", "payload"},
        "allowed_args": {"node", "topic", "payload", "key", "idempotencyKey", "deliverAt"},
        "allowed_fields": {"eventId", "delayed", "deliverAt", "receivers"},
    },
    "cancelEvent": {
        "op": "mutation",
        "required_args": {"node", "topic", "key"},
        "allowed_args": {"node", "topic", "key"},
        "allowed_fields": {"cancelled"},
    },
    "writeLog": {
        "op": "mutation",
        "required_args": {"input"},
        "allowed_args": {"input"},
        "input_required": {"level", "message"},
        "input_allowed": {"level", "message", "fields"},
        "allowed_fields": {"recorded", "timestamp"},
    },
    # Read-only Aidash data queries mirrored from server/src/apps/collections/graphql.rs (#1866).
    "tasks": {
        "op": "query",
        "required_args": set(),
        "allowed_args": {"node", "filter", "sort", "limit", "offset", "coverage"},
        "fields": {
            "items": {
                "id": None,
                "threadId": None,
                "node": None,
                "threadTitle": None,
                "cardNumber": None,
                "parentId": None,
                "title": None,
                "status": None,
                "kanbanColumn": None,
                "assignedAgent": None,
                "createdBy": None,
                "startedByDuty": None,
                "runsScript": None,
                "goalJudgment": None,
                "completedAt": None,
                "deadline": None,
                "createdAt": None,
                "updatedAt": None,
            },
            "total": None,
            "limit": None,
            "offset": None,
        },
    },
    "runs": {
        "op": "query",
        "required_args": set(),
        "allowed_args": {"node", "filter", "sort", "limit", "offset"},
        "fields": {
            "items": {
                "id": None,
                "taskId": None,
                "threadId": None,
                "node": None,
                "agentId": None,
                "agentVersion": None,
                "status": None,
                "control": None,
                "startedAt": None,
                "endedAt": None,
                "costNanocredits": None,
                "unpricedCalls": None,
                "outputs": {"kind": None, "id": None},
                "outputsHidden": None,
            },
            "total": None,
            "limit": None,
            "offset": None,
        },
    },
    "drive": {
        "op": "query",
        "required_args": set(),
        "allowed_args": {"node", "version", "filter", "sort", "limit", "offset"},
        "fields": {
            "files": {
                "id": None,
                "driveId": None,
                "node": None,
                "path": None,
                "version": None,
                "size": None,
                "mediaType": None,
                "digest": None,
                "indexed": None,
                "contentUrl": None,
            },
            "total": None,
            "limit": None,
            "offset": None,
            "versions": {
                "id": None,
                "driveId": None,
                "node": None,
                "version": None,
                "author": None,
                "taskId": None,
                "createdAt": None,
            },
        },
    },
    "people": {
        "op": "query",
        "required_args": set(),
        "allowed_args": {"node"},
        "fields": {
            "members": {
                "subject": None,
                "displayName": None,
                "avatarUrl": None,
                "nodeRoles": None,
                "isTenantAdministrator": None,
            },
            "agents": {
                "node": None,
                "id": None,
                "version": None,
                "name": None,
                "description": None,
            },
        },
    },
    "duties": {
        "op": "query",
        "required_args": set(),
        "allowed_args": {"node", "filter", "sort", "limit", "offset"},
        "fields": {
            "items": {
                "id": None,
                "node": None,
                "threadId": None,
                "name": None,
                "enabled": None,
                "halt": None,
                "requester": None,
                "triggers": {
                    "id": None,
                    "kind": None,
                    "fromNode": None,
                    "node": None,
                    "topic": None,
                    "collectionName": None,
                    "whileBusy": None,
                    "schedule": None,
                    "timeZone": None,
                    "everySeconds": None,
                },
                "firings": {
                    "id": None,
                    "triggerId": None,
                    "source": None,
                    "occurredAt": None,
                    "outcome": None,
                    "taskId": None,
                    "runId": None,
                },
            },
            "total": None,
            "limit": None,
            "offset": None,
        },
    },
    "decisions": {
        "op": "query",
        "required_args": set(),
        "allowed_args": {"node", "filter", "sort", "limit", "offset"},
        "fields": {
            "items": {
                "id": None,
                "kind": None,
                "node": None,
                "cardThreadId": None,
                "cardNumber": None,
                "waitingSince": None,
                "waitingSeconds": None,
                "link": None,
            },
            "total": None,
            "limit": None,
            "offset": None,
        },
    },
    "spend": {
        "op": "query",
        "required_args": set(),
        "allowed_args": {"node", "filter", "sort", "limit", "offset"},
        "fields": {
            "items": {
                "id": None,
                "scopeKind": None,
                "scopeRef": None,
                "period": None,
                "softLimitNanocredits": None,
                "hardLimitNanocredits": None,
                "spentNanocredits": None,
                "unpricedCalls": None,
                "standing": None,
                "windowStart": None,
                "nextReset": None,
            },
            "total": None,
            "limit": None,
            "offset": None,
        },
    },
    "settings": {
        "op": "query",
        "required_args": set(),
        "allowed_args": {"node"},
        "fields": {
            "viewer": {
                "subject": None,
                "displayName": None,
                "timeZone": None,
                "locale": None,
            },
            "tenant": {
                "name": None,
                "label": None,
                "defaultTimeZone": None,
            },
            "nodes": {
                "name": None,
                "label": None,
                "isDefault": None,
                "defaultTimeZone": None,
            },
            "budgets": {
                "id": None,
                "scopeKind": None,
                "scopeRef": None,
                "period": None,
                "softLimitNanocredits": None,
                "hardLimitNanocredits": None,
                "standing": None,
            },
        },
    },
}


def _parse_selection_tree(text: str) -> dict[str, Any]:
    tokens = re.findall(r"\{|\}|[A-Za-z_][A-Za-z0-9_]*", text)
    pos = 0

    def parse_block() -> dict[str, Any]:
        nonlocal pos
        node: dict[str, Any] = {}
        while pos < len(tokens):
            tok = tokens[pos]
            if tok == "}":
                pos += 1
                if not node:
                    raise AssertionError("empty GraphQL selection set")
                return node
            if tok == "{":
                raise AssertionError("unexpected '{' in GraphQL selection set")
            pos += 1
            if pos < len(tokens) and tokens[pos] == "{":
                pos += 1
                node[tok] = parse_block()
            else:
                node[tok] = None
        raise AssertionError("unterminated GraphQL selection set")

    result = parse_block()
    if pos != len(tokens):
        raise AssertionError(f"unexpected trailing GraphQL tokens: {tokens[pos:]}")
    return result


def _validate_selection_tree(
    field_name: str,
    selection: dict[str, Any],
    schema_fields: dict[str, Any],
    path: str = "",
) -> None:
    for name, sub in selection.items():
        full = f"{path}.{name}" if path else name
        if name not in schema_fields:
            raise AssertionError(f"{field_name}: unknown selection field '{full}'")
        expected = schema_fields[name]
        if expected is None and sub is not None:
            raise AssertionError(f"{field_name}: scalar field '{full}' must not have sub-selection")
        if expected is not None:
            if not isinstance(sub, dict) or not sub:
                raise AssertionError(f"{field_name}: object field '{full}' requires sub-selection")
            _validate_selection_tree(field_name, sub, expected, full)


def _parse_graphql_root(query: str) -> tuple[str, str, set[str], dict[str, Any]]:
    match = re.search(
        r"\b(query|mutation)\b(?:\s+\w+)?(?:\s*\([^)]*\))?\s*\{\s*(\w+)\s*(?:\(([^)]*)\))?\s*\{",
        query,
        re.DOTALL,
    )
    if not match:
        raise AssertionError(f"could not parse GraphQL operation: {query}")
    op_kind, field_name, raw_args = match.groups()
    arg_names = set(re.findall(r"\b(\w+)\s*:", raw_args or ""))
    # Find the matching closing brace for the root field selection set.
    start = match.end()
    depth = 1
    end = start
    while end < len(query) and depth > 0:
        if query[end] == "{":
            depth += 1
        elif query[end] == "}":
            depth -= 1
        end += 1
    if depth != 0:
        raise AssertionError(f"unbalanced braces in GraphQL operation: {query}")
    selection_tree = _parse_selection_tree(query[start:end])
    return op_kind, field_name, arg_names, selection_tree


def _validate_script_operation(
    query: str,
    variables: dict[str, Any],
) -> tuple[str, dict[str, Any]]:
    op_kind, field_name, arg_names, selection_tree = _parse_graphql_root(query)
    spec = _SCRIPT_SCHEMA_CONTRACT[field_name]
    if op_kind != spec["op"]:
        raise AssertionError(f"{field_name}: expected {spec['op']}, got {op_kind}")
    unknown_args = arg_names - spec["allowed_args"]
    if unknown_args:
        raise AssertionError(f"{field_name}: unknown args {sorted(unknown_args)}")
    missing_args = spec["required_args"] - set(variables.keys())
    if missing_args:
        raise AssertionError(f"{field_name}: missing required variable(s) {sorted(missing_args)}")
    unknown_vars = set(variables.keys()) - spec["allowed_args"]
    if unknown_vars:
        raise AssertionError(f"{field_name}: unexpected variable(s) {sorted(unknown_vars)}")
    if "fields" in spec:
        _validate_selection_tree(field_name, selection_tree, spec["fields"])
    else:
        unknown_fields = set(selection_tree.keys()) - spec["allowed_fields"]
        if unknown_fields:
            raise AssertionError(f"{field_name}: unknown selection fields {sorted(unknown_fields)}")
    if "input_allowed" in spec:
        gql_input = variables.get("input")
        if not isinstance(gql_input, dict):
            raise AssertionError(f"{field_name}: variables.input must be an object")
        unknown_in = set(gql_input.keys()) - spec["input_allowed"]
        if unknown_in:
            raise AssertionError(f"{field_name}: unknown input fields {sorted(unknown_in)}")
        missing_in = spec["input_required"] - set(gql_input.keys())
        if missing_in:
            raise AssertionError(f"{field_name}: missing required input fields {sorted(missing_in)}")
    return field_name, selection_tree


def _extract_example_blocks(path: Path) -> list[tuple[str, str]]:
    text = path.read_text(encoding="utf-8")
    return re.findall(r"```(python|ts)\n(.*?)```", text, re.DOTALL)


class _MockAppApiServer:
    def __init__(self) -> None:
        self.requests: list[dict[str, Any]] = []
        self.content_bytes = b"drive-stream-payload-" * 1024
        self.graphql_error: dict[str, Any] | None = None
        self.call_script_tool_override: dict[str, Any] | None = None
        self.seen_operations: list[str] = []
        outer = self

        class Handler(BaseHTTPRequestHandler):
            def do_POST(self) -> None:
                length = int(self.headers.get("Content-Length", "0"))
                raw = self.rfile.read(length).decode("utf-8")
                body = json.loads(raw)
                outer.requests.append(
                    {
                        "method": "POST",
                        "path": self.path,
                        "auth": self.headers.get("Authorization"),
                        "body": body,
                    }
                )
                if self.path != "/api/app":
                    self.send_response(404)
                    self.end_headers()
                    return
                if outer.graphql_error is not None:
                    resp = {"data": None, "errors": [outer.graphql_error]}
                else:
                    try:
                        resp = {"data": outer._dispatch(body["query"], body.get("variables") or {})}
                    except AssertionError as exc:
                        resp = {"data": None, "errors": [{"message": str(exc), "extensions": {"code": "SCHEMA_MISMATCH"}}]}
                encoded = json.dumps(resp).encode("utf-8")
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(encoded)))
                self.end_headers()
                self.wfile.write(encoded)

            def do_GET(self) -> None:
                parsed = urlparse(self.path)
                query_params = parse_qs(parsed.query)
                outer.requests.append(
                    {
                        "method": "GET",
                        "path": parsed.path,
                        "query": query_params,
                        "auth": self.headers.get("Authorization"),
                    }
                )
                if parsed.path != "/api/app/drive/content":
                    self.send_response(404)
                    self.end_headers()
                    return
                # Mirror AppDriveContentQuery (#[serde(deny_unknown_fields)]): node, path, optional version.
                unknown_q = set(query_params.keys()) - {"node", "path", "version"}
                missing_q = {"node", "path"} - set(query_params.keys())
                bad_version = False
                if "version" in query_params:
                    try:
                        bad_version = int(query_params["version"][0]) < 0
                    except ValueError:
                        bad_version = True
                if unknown_q or missing_q or bad_version:
                    err_body = json.dumps(
                        {
                            "error": (
                                f"invalid drive content query: unknown={sorted(unknown_q)} "
                                f"missing={sorted(missing_q)} bad_version={bad_version}"
                            )
                        }
                    ).encode("utf-8")
                    self.send_response(400)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(err_body)))
                    self.end_headers()
                    self.wfile.write(err_body)
                    return
                self.send_response(200)
                self.send_header("Content-Type", "application/octet-stream")
                self.send_header("Content-Length", str(len(outer.content_bytes)))
                self.end_headers()
                self.wfile.write(outer.content_bytes)

            def log_message(self, format: str, *args: object) -> None:
                return

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.url = f"http://127.0.0.1:{self.server.server_address[1]}/"
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)

    def _dispatch(self, query: str, variables: dict[str, Any]) -> dict[str, Any]:
        rec = {
            "id": "rec-1",
            "collectionId": "col-1",
            "version": 1,
            "data": {"invoice_id": "INV-1"},
            "createdBy": "alice",
            "createdAt": "2026-12-19T00:00:00Z",
            "updatedBy": "alice",
            "updatedAt": "2026-12-19T00:00:00Z",
            "deletedAt": None,
            "deletedBy": None,
            "purgeAfter": None,
        }
        if "query Me" in query:
            self.seen_operations.append("me")
            return {"me": {"tenant": "acme", "subject": "alice"}}
        if "mutation Notify" in query:
            self.seen_operations.append("notify")
            return {"notify": {"id": "n-1", "createdAt": "2026-12-19T00:00:00Z", "deduplicated": False}}
        if "query Records(" in query:
            return {"records": {"records": [rec], "total": 1, "limit": 50, "offset": 0, "references": {}}}
        if "query Record(" in query:
            return {"record": rec}
        if "query RecordVersions(" in query:
            return {
                "recordVersions": [
                    {
                        "id": "ver-1",
                        "recordId": "rec-1",
                        "collectionId": "col-1",
                        "version": 1,
                        "changeKind": "INSERTED",
                        "data": rec["data"],
                        "changedFields": ["invoice_id"],
                        "provenance": {
                            "changedBy": "alice",
                            "changedAt": "2026-12-19T00:00:00Z",
                            "runId": None,
                            "appVersionId": None,
                            "scriptToolVersion": "normalize-invoice@1.0.0",
                            "causeEventId": None,
                        },
                        "evidence": [],
                    }
                ]
            }
        if "query AggregateRecords(" in query:
            return {"aggregateRecords": [{"groups": {}, "totalCount": 3, "values": {"sum_amt": 42}, "skipped": {}}]}
        if "mutation InsertRecord(" in query:
            return {"insertRecord": {"record": rec, "version": 1, "changedFields": ["invoice_id"]}}
        if "mutation UpdateRecord(" in query:
            return {"updateRecord": {"record": {**rec, "version": 2}, "version": 2, "changedFields": ["status"]}}
        if "mutation DeleteRecord(" in query:
            return {"deleteRecord": {"record": {**rec, "version": 3, "deletedAt": "2026-12-19T01:00:00Z"}, "version": 3, "changedFields": []}}
        if "mutation RestoreRecord(" in query:
            return {"restoreRecord": {"record": {**rec, "version": 4}, "version": 4, "changedFields": []}}
        if "mutation BatchWriteRecords(" in query:
            return {"batchWriteRecords": [{"changeKind": "INSERTED", "record": rec}]}
        for field_name in _SCRIPT_SCHEMA_CONTRACT:
            if re.search(rf"\b{field_name}\s*(\(|\{{)", query):
                validated_name, selection = _validate_script_operation(query, variables)
                self.seen_operations.append(validated_name)
                if validated_name == "tasks":
                    return {
                        "tasks": {
                            "items": [
                                {
                                    "id": "task-1",
                                    "threadId": "thread-1",
                                    "node": "node-alpha",
                                    "threadTitle": "Invoices",
                                    "cardNumber": 1,
                                    "parentId": None,
                                    "title": "Review invoice",
                                    "status": "open",
                                    "kanbanColumn": "doing",
                                    "assignedAgent": None,
                                    "createdBy": "alice",
                                    "startedByDuty": None,
                                    "runsScript": False,
                                    "goalJudgment": None,
                                    "completedAt": None,
                                    "deadline": None,
                                    "createdAt": "2026-12-19T00:00:00Z",
                                    "updatedAt": "2026-12-19T00:00:00Z",
                                }
                            ],
                            "total": 1,
                            "limit": 10,
                            "offset": 0,
                        }
                    }
                if validated_name == "runs":
                    return {
                        "runs": {
                            "items": [
                                {
                                    "id": "run-1",
                                    "taskId": "task-1",
                                    "threadId": "thread-1",
                                    "node": "node-alpha",
                                    "agentId": "reviewer",
                                    "agentVersion": "1.0.0",
                                    "status": "completed",
                                    "control": "normal",
                                    "startedAt": "2026-12-19T00:00:00Z",
                                    "endedAt": "2026-12-19T00:01:00Z",
                                    "costNanocredits": 100,
                                    "unpricedCalls": 0,
                                    "outputs": [{"kind": "task", "id": "task-1"}],
                                    "outputsHidden": False,
                                }
                            ],
                            "total": 1,
                            "limit": 10,
                            "offset": 0,
                        }
                    }
                if validated_name == "drive":
                    ver = variables.get("version", 1)
                    return {
                        "drive": {
                            "files": [
                                {
                                    "id": "entry-1",
                                    "driveId": "drive-1",
                                    "node": "node-alpha",
                                    "path": "notes.txt",
                                    "version": ver,
                                    "size": 11,
                                    "mediaType": "text/plain",
                                    "digest": "sha256:00",
                                    "indexed": False,
                                    "contentUrl": f"/api/app/drive/content?node=node-alpha&path=notes.txt&version={ver}",
                                }
                            ],
                            "total": 1,
                            "limit": 10,
                            "offset": 0,
                            "versions": [
                                {
                                    "id": "ver-1",
                                    "driveId": "drive-1",
                                    "node": "node-alpha",
                                    "version": ver,
                                    "author": "alice",
                                    "taskId": None,
                                    "createdAt": "2026-12-19T00:00:00Z",
                                }
                            ],
                        }
                    }
                if validated_name == "people":
                    return {
                        "people": {
                            "members": [
                                {
                                    "subject": "alice",
                                    "displayName": "Alice",
                                    "avatarUrl": None,
                                    "nodeRoles": {"node-alpha": "admin"},
                                    "isTenantAdministrator": True,
                                }
                            ],
                            "agents": [
                                {
                                    "node": "node-alpha",
                                    "id": "reviewer",
                                    "version": "1.0.0",
                                    "name": {"en": "Reviewer"},
                                    "description": None,
                                }
                            ],
                        }
                    }
                if validated_name == "duties":
                    return {
                        "duties": {
                            "items": [
                                {
                                    "id": "duty-1",
                                    "node": "node-alpha",
                                    "threadId": "thread-1",
                                    "name": "Nightly",
                                    "enabled": True,
                                    "halt": None,
                                    "requester": "alice",
                                    "triggers": [
                                        {
                                            "id": "trig-1",
                                            "kind": "topic",
                                            "fromNode": None,
                                            "node": "node-alpha",
                                            "topic": "invoice.ready",
                                            "collectionName": None,
                                            "whileBusy": "all",
                                            "schedule": None,
                                            "timeZone": None,
                                            "everySeconds": None,
                                        }
                                    ],
                                    "firings": [
                                        {
                                            "id": "fire-1",
                                            "triggerId": "trig-1",
                                            "source": "topic",
                                            "occurredAt": "2026-12-19T00:00:00Z",
                                            "outcome": "started",
                                            "taskId": "task-1",
                                            "runId": "run-1",
                                        }
                                    ],
                                }
                            ],
                            "total": 1,
                            "limit": 10,
                            "offset": 0,
                        }
                    }
                if validated_name == "decisions":
                    return {
                        "decisions": {
                            "items": [
                                {
                                    "id": "dec-1",
                                    "kind": "approval",
                                    "node": "node-alpha",
                                    "cardThreadId": "thread-1",
                                    "cardNumber": 1,
                                    "waitingSince": "2026-12-19T00:00:00Z",
                                    "waitingSeconds": 42,
                                    "link": "/collaboration?card=1",
                                }
                            ],
                            "total": 1,
                            "limit": 10,
                            "offset": 0,
                        }
                    }
                if validated_name == "spend":
                    return {
                        "spend": {
                            "items": [
                                {
                                    "id": "bud-1",
                                    "scopeKind": "node",
                                    "scopeRef": "node-alpha",
                                    "period": "monthly",
                                    "softLimitNanocredits": 1000,
                                    "hardLimitNanocredits": 2000,
                                    "spentNanocredits": 100,
                                    "unpricedCalls": 0,
                                    "standing": "ok",
                                    "windowStart": "2026-12-01T00:00:00Z",
                                    "nextReset": "2027-01-01T00:00:00Z",
                                }
                            ],
                            "total": 1,
                            "limit": 10,
                            "offset": 0,
                        }
                    }
                if validated_name == "settings":
                    return {
                        "settings": {
                            "viewer": {
                                "subject": "alice",
                                "displayName": "Alice",
                                "timeZone": "UTC",
                                "locale": "ja-JP",
                            },
                            "tenant": {
                                "name": "acme",
                                "label": "Acme",
                                "defaultTimeZone": "UTC",
                            },
                            "nodes": [
                                {
                                    "name": "node-alpha",
                                    "label": "Alpha",
                                    "isDefault": True,
                                    "defaultTimeZone": "UTC",
                                }
                            ],
                            "budgets": [
                                {
                                    "id": "bud-1",
                                    "scopeKind": "node",
                                    "scopeRef": "node-alpha",
                                    "period": "monthly",
                                    "softLimitNanocredits": 1000,
                                    "hardLimitNanocredits": 2000,
                                    "standing": "ok",
                                }
                            ],
                        }
                    }
                if validated_name == "scriptTool":
                    return {
                        "scriptTool": {
                            "id": variables["id"],
                            "version": variables["version"],
                            "language": "python",
                            "replay": "read_only",
                            "declaredEffects": [],
                            "pure": True,
                            "inputSchema": {"type": "object"},
                            "outputSchema": {"type": "object"},
                            "image": "sha256:img-1",
                            "bundledApp": None,
                            "dependencies": [],
                            "tests": [],
                        }
                    }
                if validated_name == "callScriptTool":
                    if "output" not in selection:
                        raise AssertionError("callScriptTool must select 'output'")
                    if self.call_script_tool_override is not None:
                        return {"callScriptTool": self.call_script_tool_override}
                    return {
                        "callScriptTool": {
                            "invocationId": "01950000-0000-7000-8000-000000000001",
                            "tool": variables["toolRef"],
                            "status": "succeeded",
                            "deduplicated": False,
                            "replay": "read_only",
                            "imageDigest": "sha256:img-1",
                            "output": {"invoice_id": "INV-42"},
                            "error": None,
                            "logs": [],
                        }
                    }
                if validated_name == "generateWithModel":
                    inp = variables["input"]
                    has_schema = "schema" in inp and inp["schema"] is not None
                    structured = {"category": "billing", "ok": True} if has_schema else None
                    return {
                        "generateWithModel": {
                            "modelCallId": "mc-1",
                            "model": inp["model"],
                            "text": json.dumps(structured) if structured is not None else "plain text reply",
                            "structuredOutput": structured,
                            "inputTokens": 12,
                            "outputTokens": 8,
                        }
                    }
                if validated_name == "runAgent":
                    inp = variables["input"]
                    return {
                        "runAgent": {
                            "taskId": "task-1",
                            "runId": "run-1",
                            "status": "completed",
                            "eventTopic": None,
                            "eventKey": None,
                            "output": {"approved": True, "answer": "done"},
                            "outputText": '{"approved":true,"answer":"done"}',
                            "topologyParticipantAdded": False,
                        }
                    }
                if validated_name == "startAgent":
                    inp = variables["input"]
                    return {
                        "startAgent": {
                            "taskId": "task-2",
                            "runId": "run-2",
                            "status": "started",
                            "eventTopic": "agent.completed",
                            "eventKey": inp["eventKey"],
                            "output": None,
                            "outputText": None,
                            "topologyParticipantAdded": False,
                        }
                    }
                if validated_name == "emitEvent":
                    deliver_at = variables.get("deliverAt")
                    return {
                        "emitEvent": {
                            "eventId": "ev-1",
                            "delayed": deliver_at is not None,
                            "deliverAt": deliver_at,
                            "receivers": 0 if deliver_at is not None else 2,
                        }
                    }
                if validated_name == "cancelEvent":
                    return {"cancelEvent": {"cancelled": True}}
                if validated_name == "writeLog":
                    return {"writeLog": {"recorded": True, "timestamp": "2026-12-19T00:00:00Z"}}
        raise AssertionError(f"unexpected GraphQL query: {query}")

    def start(self) -> None:
        self.thread.start()

    def stop(self) -> None:
        self.server.shutdown()
        self.server.server_close()


class ScriptSdkTest(unittest.TestCase):
    def setUp(self) -> None:
        self.api = _MockAppApiServer()
        self.api.start()

    def tearDown(self) -> None:
        self.api.stop()

    def _env(self, **extra: str) -> dict[str, str]:
        env = {
            "AIDASH_API_URL": self.api.url,
            "AIDASH_APP_TOKEN": "tok-test-123",
            "AIDASH_NODE": "node-alpha",
        }
        env.update(extra)
        return env

    def test_help_topics_and_unknown_topic(self) -> None:
        expected = ("data", "records", "events", "tools", "model", "agent", "notify", "me", "log", "effects", "examples")
        self.assertIn("aidash", aidash.help())
        for topic in expected:
            text = aidash.help(topic)
            self.assertTrue(text.strip(), f"empty help topic {topic}")
        with self.assertRaises(KeyError):
            aidash.help("nonexistent")

        proc = subprocess.run([str(SDK_BIN), "help", "effects"], capture_output=True, text=True)
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn("records:read", proc.stdout)
        self.assertIn("model:<name>", proc.stdout)
        bad = subprocess.run([str(SDK_BIN), "help", "nope"], capture_output=True, text=True)
        self.assertNotEqual(bad.returncode, 0)

    def test_python_sdk_graphql_and_drive_content(self) -> None:
        with patch.dict(os.environ, self._env(), clear=False):
            os.environ.pop("AIDASH_SDK_MOCK_MODELS", None)
            self.assertEqual(aidash.me(), {"tenant": "acme", "subject": "alice"})
            self.assertEqual(
                aidash.notify("Ready", "Report complete", link="/apps/reports"),
                {"id": "n-1", "createdAt": "2026-12-19T00:00:00Z", "deduplicated": False},
            )
            self.assertNotIn("recipient", self.api.requests[-1]["body"]["variables"])

            # All 9 records operations
            page = aidash.data.records.query("invoices", limit=50, offset=0, filter={"op": "eq", "field": "status", "value": "open"})
            self.assertEqual(page["total"], 1)
            self.assertEqual(aidash.data.records.get("invoices", "rec-1")["id"], "rec-1")
            self.assertEqual(aidash.data.records.versions("invoices", "rec-1")[0]["version"], 1)
            self.assertEqual(
                aidash.data.records.aggregate("invoices", [{"name": "sum_amt", "op": "SUM", "field": "amount", "valueType": "NUMBER"}])[0]["totalCount"],
                3,
            )
            self.assertEqual(
                aidash.data.records.insert("invoices", {"invoice_id": "INV-1"}, idempotency_key="idem-ins")["version"],
                1,
            )
            self.assertEqual(
                aidash.data.records.update("invoices", "rec-1", 1, {"status": "paid"}, idempotency_key="idem-upd")["version"],
                2,
            )
            self.assertEqual(aidash.data.records.delete("invoices", "rec-1", 2)["version"], 3)
            self.assertEqual(aidash.data.records.restore("invoices", "rec-1")["version"], 4)
            self.assertEqual(
                aidash.data.records.batch("invoices", [{"op": "insert", "data": {"invoice_id": "INV-1"}}])[0]["changeKind"],
                "INSERTED",
            )

            # A Record write carries its key as an argument, and only when given.
            records = aidash.data.records
            for write in (
                lambda **key: records.insert("invoices", {"invoice_id": "INV-1"}, **key),
                lambda **key: records.update("invoices", "rec-1", 1, {"status": "paid"}, **key),
                lambda **key: records.delete("invoices", "rec-1", 2, **key),
                lambda **key: records.restore("invoices", "rec-1", **key),
                lambda **key: records.batch("invoices", [{"op": "restore", "id": "rec-1"}], **key),
            ):
                write(idempotency_key="once")
                body = self.api.requests[-1]["body"]
                self.assertEqual(body["variables"]["idempotencyKey"], "once")
                self.assertIn("idempotencyKey: $idempotencyKey", body["query"])
                write()
                self.assertNotIn("idempotencyKey", self.api.requests[-1]["body"]["variables"])

            # All 8 read-only Aidash data kinds + drive_content streaming
            sort_spec = [{"field": "id", "valueType": "TEXT", "direction": "ASC"}]
            for kind in ("tasks", "runs", "duties", "decisions", "spend"):
                res = getattr(aidash.data, kind)(limit=10, sort=sort_spec)
                self.assertEqual(res["total"], 1)
                self.assertEqual(len(res["items"]), 1)
            # Every Task of the Tenant is no Node's, not even the command's own.
            aidash.data.tasks(coverage="COMPLETE", limit=10)
            self.assertEqual(
                self.api.requests[-1]["body"]["variables"],
                {"limit": 10, "coverage": "COMPLETE"},
            )
            drive_res = aidash.data.drive(version=3, limit=10, sort=sort_spec)
            self.assertEqual(drive_res["total"], 1)
            self.assertEqual(drive_res["files"][0]["version"], 3)
            self.assertEqual(drive_res["versions"][0]["version"], 3)
            people_res = aidash.data.people()
            self.assertEqual(people_res["members"][0]["subject"], "alice")
            self.assertEqual(people_res["agents"][0]["id"], "reviewer")
            self.assertEqual(aidash.data.settings()["viewer"]["locale"], "ja-JP")

            raw = aidash.data.drive_content("notes.txt", version=3)
            self.assertEqual(raw, self.api.content_bytes)
            self.assertEqual(self.api.requests[-1]["query"], {"node": ["node-alpha"], "path": ["notes.txt"], "version": ["3"]})
            with self.assertRaises(aidash.AidashError):
                aidash.data.drive_content("notes.txt", version=-1)
            with self.assertRaises(aidash.AidashError):
                aidash.data.drive_content("notes.txt", version=True)  # type: ignore[arg-type]
            with tempfile.TemporaryDirectory() as td:
                dest = Path(td) / "file.bin"
                meta = aidash.data.drive_content("notes.txt", dest=dest)
                self.assertEqual(meta["bytes"], len(self.api.content_bytes))
                self.assertEqual(dest.read_bytes(), self.api.content_bytes)

            # Events, tools, live model, agent, writeLog
            emitted = aidash.events.send("invoice.ready", {"id": "1"}, key="k1")
            self.assertEqual(emitted, {"eventId": "ev-1", "delayed": False, "deliverAt": None, "receivers": 2})
            scheduled = aidash.events.send_later("invoice.check", {"id": "1"}, delay_seconds=60, key="k2")
            self.assertTrue(scheduled["delayed"])
            self.assertIsNotNone(scheduled["deliverAt"])
            scheduled_exact = aidash.events.send_later(
                "invoice.check",
                {"id": "1"},
                deliver_at="2026-12-20T00:00:00Z",
                key="k3",
            )
            self.assertEqual(scheduled_exact["deliverAt"], "2026-12-20T00:00:00Z")
            self.assertEqual(aidash.events.cancel("invoice.check", "k2"), {"cancelled": True})
            with self.assertRaises(aidash.AidashError):
                aidash.events.send_later("x", {}, delay_seconds=1, deliver_at="2026-12-20T00:00:00Z", key="k4")
            with self.assertRaises(aidash.AidashError):
                aidash.events.send_later("x", {}, delay_seconds=1, key="   ")

            info = aidash.tools.get("normalize-invoice", "1.2.0")
            self.assertEqual(info["id"], "normalize-invoice")
            self.assertTrue(info["pure"])
            self.assertEqual(
                aidash.tools.call(
                    "normalize-invoice@1.2.0",
                    {"raw": "inv 42"},
                    idempotency_key="idem-t",
                ),
                {"invoice_id": "INV-42"},
            )
            self.assertEqual(self.api.requests[-1]["body"]["variables"]["idempotencyKey"], "idem-t")
            record = {
                "invocationId": "01950000-0000-7000-8000-000000000002",
                "tool": "normalize-invoice@1.2.0",
                "status": "succeeded",
                "deduplicated": False,
                "replay": "read_only",
                "imageDigest": "sha256:img-1",
                "output": None,
                "error": None,
                "logs": [],
            }
            self.api.call_script_tool_override = record
            self.assertIsNone(aidash.tools.call("normalize-invoice@1.2.0", {"raw": "null"}))
            # A call that did not succeed is an error, never a value the script goes on with.
            for status, reason in (
                ("refused", "the input does not match the tool's input schema"),
                ("failed", "exit status 1"),
                ("cancelled", None),
                ("uncertain", None),
                ("running", None),
            ):
                self.api.call_script_tool_override = {**record, "status": status, "error": reason, "imageDigest": None}
                with self.assertRaises(aidash.AidashError) as failed:
                    aidash.tools.call("normalize-invoice@1.2.0", {"raw": "x"})
                self.assertEqual(failed.exception.code, f"SCRIPT_TOOL_{status.upper()}")
                self.assertEqual(failed.exception.details["status"], status)
                self.assertIn(reason or status, str(failed.exception))
            self.api.call_script_tool_override = None

            self.assertEqual(
                aidash.model.generate(
                    "claude-sonnet@1.0.0",
                    "ping",
                    schema={"type": "object", "required": ["ok"]},
                    instructions="Reply in JSON",
                    max_output_tokens=256,
                    retry_key="rk-1",
                ),
                {"category": "billing", "ok": True},
            )
            self.assertEqual(
                aidash.model.generate("claude-sonnet@1.0.0", "plain ping"),
                "plain text reply",
            )
            self.assertEqual(
                aidash.agent.run(
                    "reviewer@1.0.0",
                    title="Review",
                    prompt="Check payload",
                    output_schema={"type": "object", "required": ["answer"]},
                    timeout_secs=30,
                )["status"],
                "completed",
            )
            self.assertEqual(
                aidash.agent.run(
                    policy_id="auto-draft",
                    reason="Draft follow-up",
                    draft={"instructions": "check", "model": "m@1.0.0", "tools": []},
                    title="Draft",
                    prompt="Draft response",
                )["runId"],
                "run-1",
            )
            self.assertEqual(
                aidash.agent.start(
                    "reviewer@1.0.0",
                    event_key="job-1",
                    title="Async review",
                    prompt="Check later",
                )["eventKey"],
                "job-1",
            )
            with self.assertRaises(aidash.AidashError):
                aidash.agent.run(
                    "reviewer@1.0.0",
                    policy_id="auto-draft",
                    draft={},
                    title="Bad",
                    prompt="Both set",
                )

            written = aidash.log.write(
                "info",
                "recorded step",
                fields={"step": 1},
            )
            self.assertTrue(written["recorded"])

            # Verify Bearer header sent on requests
            self.assertTrue(all(req["auth"] == "Bearer tok-test-123" for req in self.api.requests))

            # GraphQL error propagation
            self.api.graphql_error = {"message": "undeclared effect aidash:spend", "extensions": {"code": "FORBIDDEN"}}
            with self.assertRaises(aidash.GraphQLError) as ctx:
                aidash.data.spend()
            self.assertEqual(ctx.exception.code, "FORBIDDEN")

    def test_mock_models_and_json_schema_validation(self) -> None:
        mock_cfg = json.dumps({
            "m-a": [{"model": "m-a", "output": {"count": 2}}, {"output": None}],
            "m-b": [{"error": "simulated failure"}],
        })
        with patch.dict(os.environ, {"AIDASH_API_URL": "http://127.0.0.1:1/", "AIDASH_SDK_MOCK_MODELS": mock_cfg}, clear=False):
            os.environ.pop("AIDASH_SDK_MOCK_STATE_FILE", None)
            self.assertEqual(
                aidash.model.generate("m-a", "first", schema={"type": "object", "required": ["count"], "properties": {"count": {"type": "integer"}}}),
                {"count": 2},
            )
            self.assertIsNone(aidash.model.generate("m-a", "second", schema={"type": "null"}))
            with self.assertRaises(aidash.AidashError) as exhausted:
                aidash.model.generate("m-a", "third")
            self.assertEqual(exhausted.exception.code, "MOCK_QUEUE_EXHAUSTED")
            with self.assertRaises(aidash.AidashError) as err_env:
                aidash.model.generate("m-b", "boom")
            self.assertEqual(err_env.exception.code, "MOCK_MODEL_ERROR")

        # Schema edge cases: bool != int, enum strictness, $ref, uniqueItems, oneOf, additionalProperties
        with self.assertRaises(aidash.SchemaValidationError):
            validate_json_schema(True, {"type": "integer"})
        # As on the server, a number without a fraction is an integer.
        for whole in (1, 1.0, -2e3):
            validate_json_schema(whole, {"type": "integer"})
        for other in (1.5, float("inf"), float("nan"), "1"):
            with self.assertRaises(aidash.SchemaValidationError):
                validate_json_schema(other, {"type": "integer"})
        with self.assertRaises(aidash.SchemaValidationError):
            validate_json_schema(True, {"const": 1})
        with self.assertRaises(aidash.SchemaValidationError):
            validate_json_schema({"a": 1, "b": 2}, {"type": "object", "properties": {"a": {"type": "integer"}}, "additionalProperties": False})
        with self.assertRaises(aidash.SchemaValidationError):
            validate_json_schema([1, 1], {"type": "array", "uniqueItems": True})
        validate_json_schema([1, True], {"type": "array", "uniqueItems": True})
        validate_json_schema(
            {"id": "INV-1"},
            {"$defs": {"inv": {"type": "string", "pattern": "^INV-[0-9]+$"}}, "type": "object", "properties": {"id": {"$ref": "#/$defs/inv"}}},
        )
        with self.assertRaises(aidash.SchemaValidationError):
            validate_json_schema(6, {"oneOf": [{"multipleOf": 2}, {"multipleOf": 3}]})

    def test_log_writes_json_to_stderr_only(self) -> None:
        out_buf = io.StringIO()
        err_buf = io.StringIO()
        with patch.object(sys, "stdout", out_buf), patch.object(sys, "stderr", err_buf):
            aidash.log.info("processed batch", count=3)
        self.assertEqual(out_buf.getvalue(), "")
        entry = json.loads(err_buf.getvalue().strip())
        self.assertEqual(entry["level"], "info")
        self.assertEqual(entry["message"], "processed batch")
        self.assertEqual(entry["count"], 3)

    def test_cli_end_to_end_against_loopback_api(self) -> None:
        base_env = {**os.environ, **self._env()}
        base_env.pop("AIDASH_SDK_MOCK_MODELS", None)
        r_me = subprocess.run([str(SDK_BIN), "me"], env=base_env, capture_output=True, text=True)
        self.assertEqual(r_me.returncode, 0, r_me.stderr)
        self.assertEqual(json.loads(r_me.stdout), {"tenant": "acme", "subject": "alice"})

        r_notify = subprocess.run(
            [str(SDK_BIN), "notify", "--title", "Done", "--body", "Summary ready", "--link", "/apps/reports"],
            env=base_env,
            capture_output=True,
            text=True,
        )
        self.assertEqual(r_notify.returncode, 0, r_notify.stderr)
        self.assertEqual(json.loads(r_notify.stdout)["id"], "n-1")

        r_rec = subprocess.run(
            [str(SDK_BIN), "data", "records", "query", "--collection", "invoices", "--limit", "5"],
            env=base_env,
            capture_output=True,
            text=True,
        )
        self.assertEqual(r_rec.returncode, 0, r_rec.stderr)
        self.assertEqual(json.loads(r_rec.stdout)["total"], 1)

        r_tg = subprocess.run(
            [str(SDK_BIN), "tools", "get", "--id", "normalize-invoice", "--version", "1.2.0"],
            env=base_env,
            capture_output=True,
            text=True,
        )
        self.assertEqual(r_tg.returncode, 0, r_tg.stderr)
        self.assertEqual(json.loads(r_tg.stdout)["version"], "1.2.0")

        r_tc = subprocess.run(
            [str(SDK_BIN), "tools", "call", "--ref", "normalize-invoice@1.2.0", "--input", '{"raw":"a"}'],
            env=base_env,
            capture_output=True,
            text=True,
        )
        self.assertEqual(r_tc.returncode, 0, r_tc.stderr)
        self.assertEqual(json.loads(r_tc.stdout), {"invoice_id": "INV-42"})

        r_ev = subprocess.run(
            [str(SDK_BIN), "events", "send", "--topic", "invoice.ready", "--payload", '{"id":1}', "--key", "k1"],
            env=base_env,
            capture_output=True,
            text=True,
        )
        self.assertEqual(r_ev.returncode, 0, r_ev.stderr)
        self.assertEqual(json.loads(r_ev.stdout)["eventId"], "ev-1")

        r_evl = subprocess.run(
            [str(SDK_BIN), "events", "send-later", "--topic", "invoice.ready", "--payload", '{"id":1}', "--key", "k2", "--deliver-at", "2026-12-20T00:00:00Z"],
            env=base_env,
            capture_output=True,
            text=True,
        )
        self.assertEqual(r_evl.returncode, 0, r_evl.stderr)
        self.assertTrue(json.loads(r_evl.stdout)["delayed"])

        r_evc = subprocess.run(
            [str(SDK_BIN), "events", "cancel", "--topic", "invoice.ready", "--key", "k2"],
            env=base_env,
            capture_output=True,
            text=True,
        )
        self.assertEqual(r_evc.returncode, 0, r_evc.stderr)
        self.assertTrue(json.loads(r_evc.stdout)["cancelled"])

        r_mod = subprocess.run(
            [str(SDK_BIN), "model", "generate", "--model", "claude-sonnet@1.0.0", "--input", "hi", "--instructions", "be brief", "--max-output-tokens", "64", "--retry-key", "rk-cli"],
            env=base_env,
            capture_output=True,
            text=True,
        )
        self.assertEqual(r_mod.returncode, 0, r_mod.stderr)
        self.assertEqual(json.loads(r_mod.stdout), "plain text reply")

        r_ag = subprocess.run(
            [str(SDK_BIN), "agent", "run", "--agent", "reviewer@1.0.0", "--title", "Check", "--prompt", "Verify", "--timeout-secs", "30"],
            env=base_env,
            capture_output=True,
            text=True,
        )
        self.assertEqual(r_ag.returncode, 0, r_ag.stderr)
        self.assertEqual(json.loads(r_ag.stdout)["taskId"], "task-1")

        r_ags = subprocess.run(
            [str(SDK_BIN), "agent", "start", "--agent", "reviewer@1.0.0", "--title", "Check", "--prompt", "Verify", "--event-key", "ek-cli"],
            env=base_env,
            capture_output=True,
            text=True,
        )
        self.assertEqual(r_ags.returncode, 0, r_ags.stderr)
        self.assertEqual(json.loads(r_ags.stdout)["eventKey"], "ek-cli")

        r_lw = subprocess.run(
            [str(SDK_BIN), "log", "write", "info", "cli log", "--data", '{"step":2}'],
            env=base_env,
            capture_output=True,
            text=True,
        )
        self.assertEqual(r_lw.returncode, 0, r_lw.stderr)
        self.assertTrue(json.loads(r_lw.stdout)["recorded"])

        with tempfile.TemporaryDirectory() as td:
            out_file = Path(td) / "blob.bin"
            r_dc = subprocess.run(
                [str(SDK_BIN), "data", "drive-content", "--path", "notes.txt", "--version", "2", "--out", str(out_file)],
                env=base_env,
                capture_output=True,
                text=True,
            )
            self.assertEqual(r_dc.returncode, 0, r_dc.stderr)
            self.assertEqual(out_file.read_bytes(), self.api.content_bytes)

        r_drv = subprocess.run(
            [str(SDK_BIN), "data", "drive", "--version", "2", "--limit", "5"],
            env=base_env,
            capture_output=True,
            text=True,
        )
        self.assertEqual(r_drv.returncode, 0, r_drv.stderr)
        self.assertEqual(json.loads(r_drv.stdout)["files"][0]["version"], 2)

        r_ppl = subprocess.run(
            [str(SDK_BIN), "data", "people"],
            env=base_env,
            capture_output=True,
            text=True,
        )
        self.assertEqual(r_ppl.returncode, 0, r_ppl.stderr)
        self.assertEqual(json.loads(r_ppl.stdout)["members"][0]["subject"], "alice")

        r_ppl_bad = subprocess.run(
            [str(SDK_BIN), "data", "people", "--limit", "5"],
            env=base_env,
            capture_output=True,
            text=True,
        )
        self.assertNotEqual(r_ppl_bad.returncode, 0)

        r_tasks = subprocess.run(
            [str(SDK_BIN), "data", "tasks", "--sort", '[{"field":"id","valueType":"TEXT","direction":"ASC"}]'],
            env=base_env,
            capture_output=True,
            text=True,
        )
        self.assertEqual(r_tasks.returncode, 0, r_tasks.stderr)
        self.assertEqual(json.loads(r_tasks.stdout)["total"], 1)

        r_all = subprocess.run(
            [str(SDK_BIN), "data", "tasks", "--coverage", "COMPLETE"],
            env=base_env,
            capture_output=True,
            text=True,
        )
        self.assertEqual(r_all.returncode, 0, r_all.stderr)
        self.assertEqual(self.api.requests[-1]["body"]["variables"], {"coverage": "COMPLETE"})

        r_log = subprocess.run(
            [str(SDK_BIN), "log", "warn", "low confidence", "--data", '{"score":0.4}'],
            env=base_env,
            capture_output=True,
            text=True,
        )
        self.assertEqual(r_log.returncode, 0)
        self.assertEqual(r_log.stdout, "")
        self.assertEqual(json.loads(r_log.stderr)["score"], 0.4)

    @unittest.skipUnless(HAS_DENO, "deno is not installed locally")
    def test_typescript_sdk_check_and_loopback(self) -> None:
        chk = subprocess.run(
            ["deno", "check", str(SDK_TS_MOD)],
            capture_output=True,
            text=True,
        )
        self.assertEqual(chk.returncode, 0, chk.stderr)

        script = (
            "import * as aidash from 'aidash';\n"
            "const me = await aidash.me();\n"
            "const notice = await aidash.notify('Hi', 'Done', '/app');\n"
            "const page = await aidash.data.records.query('invoices', { limit: 10 });\n"
            "const tasks = await aidash.data.tasks({ limit: 5, sort: [{ field: 'id', valueType: 'TEXT', direction: 'ASC' }] });\n"
            "await aidash.data.tasks({ coverage: 'COMPLETE' });\n"
            "const runs = await aidash.data.runs({ limit: 5 });\n"
            "const drive = await aidash.data.drive({ version: 2, limit: 5 });\n"
            "const people = await aidash.data.people();\n"
            "const duties = await aidash.data.duties({ limit: 5 });\n"
            "const decisions = await aidash.data.decisions({ limit: 5 });\n"
            "const spend = await aidash.data.spend({ limit: 5 });\n"
            "const settings = await aidash.data.settings();\n"
            "const bytes = await aidash.data.driveContent('notes.txt', { version: 2 });\n"
            "const stream = await aidash.data.driveContentStream('notes.txt', { version: 2 });\n"
            "const streamLen = new Uint8Array(await new Response(stream).arrayBuffer()).length;\n"
            "const ev = await aidash.events.send('topic.a', { ok: true }, { key: 'k-now' });\n"
            "const evLater = await aidash.events.sendLater('topic.a', { ok: true }, { key: 'k-lat', delaySeconds: 30 });\n"
            "const evCancel = await aidash.events.cancel('topic.a', 'k-lat');\n"
            "const toolInfo = await aidash.tools.get('norm', '1.0.0');\n"
            "const toolOut = await aidash.tools.call('norm@1.0.0', { raw: 'a' });\n"
            "const modOut = await aidash.model.generate('m@1.0.0', 'hi', { type: 'object', required: ['category'] });\n"
            "const ag = await aidash.agent.run({ agent: 'rev@1.0.0', title: 'Review', prompt: 'Check' });\n"
            "const agStart = await aidash.agent.start({ policyId: 'auto', reason: 'Draft', title: 'Draft', prompt: 'Write', eventKey: 'ek-1' });\n"
            "const lw = await aidash.log.write('info', 'ts log', { fields: { ok: true } });\n"
            "const out = { me, notice, total: page.total, tasks: (tasks as { total: number }).total, runs: (runs as { total: number }).total, driveFileVersion: (drive as { files: { version: number }[] }).files[0].version, member: (people as { members: { subject: string }[] }).members[0].subject, duties: (duties as { total: number }).total, decisions: (decisions as { total: number }).total, spend: (spend as { total: number }).total, settings, bytesLen: bytes.length, streamLen, ev, evLater, evCancel, toolInfoId: toolInfo.id, toolOut, modOut, agStatus: ag.status, startKey: agStart.eventKey, logRecorded: lw.recorded };\n"
            "console.log(JSON.stringify(out));\n"
        )
        with tempfile.TemporaryDirectory() as td:
            ts_file = Path(td) / "sdk_test.ts"
            ts_file.write_text(script, encoding="utf-8")
            env = {**os.environ, **self._env()}
            env.pop("AIDASH_SDK_MOCK_MODELS", None)
            run = subprocess.run(
                [
                    "deno",
                    "run",
                    "--no-remote",
                    "--no-prompt",
                    "--cached-only",
                    "--allow-net=127.0.0.1",
                    "--allow-env=AIDASH_API_URL,AIDASH_APP_TOKEN,AIDASH_NODE,AIDASH_SDK_MOCK_MODELS",
                    "--import-map",
                    str(SDK_TS_MAP),
                    str(ts_file),
                ],
                env=env,
                capture_output=True,
                text=True,
            )
        self.assertEqual(run.returncode, 0, run.stderr)
        payload = json.loads(run.stdout)
        self.assertEqual(payload["me"], {"tenant": "acme", "subject": "alice"})
        self.assertEqual(payload["total"], 1)
        self.assertEqual(payload["tasks"], 1)
        self.assertIn(
            {"coverage": "COMPLETE"},
            [(request.get("body") or {}).get("variables") for request in self.api.requests],
        )
        self.assertEqual(payload["runs"], 1)
        self.assertEqual(payload["driveFileVersion"], 2)
        self.assertEqual(payload["member"], "alice")
        self.assertEqual(payload["duties"], 1)
        self.assertEqual(payload["decisions"], 1)
        self.assertEqual(payload["spend"], 1)
        self.assertEqual(payload["settings"]["viewer"]["locale"], "ja-JP")
        self.assertEqual(payload["bytesLen"], len(self.api.content_bytes))
        self.assertEqual(payload["streamLen"], len(self.api.content_bytes))
        self.assertEqual(payload["ev"]["eventId"], "ev-1")
        self.assertTrue(payload["evLater"]["delayed"])
        self.assertTrue(payload["evCancel"]["cancelled"])
        self.assertEqual(payload["toolInfoId"], "norm")
        self.assertEqual(payload["toolOut"], {"invoice_id": "INV-42"})
        self.assertEqual(payload["modOut"], {"category": "billing", "ok": True})
        self.assertEqual(payload["agStatus"], "completed")
        self.assertEqual(payload["startKey"], "ek-1")
        self.assertTrue(payload["logRecorded"])

    def test_skill_examples_execute_against_mock_graphql_server(self) -> None:
        blocks = _extract_example_blocks(SKILL_EXAMPLES_MD)
        self.assertEqual(
            [lang for lang, _ in blocks],
            ["python", "ts", "python", "ts", "python", "ts"],
            "expected Examples 1-6 (alternating python/ts) in examples.md",
        )
        base_env = {**os.environ, **self._env()}
        base_env["PYTHONPATH"] = str(SDK_PYTHON_DIR)
        base_env.pop("AIDASH_SDK_MOCK_MODELS", None)
        mock_models = json.dumps(
            {"classifier-model": [{"output": {"category": "billing", "urgent": True}}]}
        )
        expected_ops = {
            "scriptTool",
            "callScriptTool",
            "generateWithModel",
            "runAgent",
            "startAgent",
            "emitEvent",
            "cancelEvent",
            "writeLog",
        }
        expected_live = {
            "toolInfoId": "normalize-invoice",
            "toolOutput": {"invoice_id": "INV-42"},
            "classification": {"category": "billing", "ok": True},
            "runStatus": "completed",
            "startEventKey": "review-job-1",
            "eventId": "ev-1",
            "delayed": True,
            "cancelled": True,
            "logRecorded": True,
        }

        with tempfile.TemporaryDirectory() as td:
            tmp = Path(td)
            # Example 1: pure Python
            ex1 = tmp / "ex1.py"
            ex1.write_text(blocks[0][1], encoding="utf-8")
            r1 = subprocess.run(
                [sys.executable, str(ex1)],
                input=json.dumps({"raw": " inv / 2026_0042 "}),
                capture_output=True,
                text=True,
            )
            self.assertEqual(r1.returncode, 0, r1.stderr)
            self.assertEqual(json.loads(r1.stdout), {"invoice_id": "INV-2026-0042"})

            # Example 3: mocked Python model.generate
            ex3 = tmp / "ex3.py"
            ex3.write_text(blocks[2][1], encoding="utf-8")
            r3 = subprocess.run(
                [sys.executable, str(ex3)],
                input=json.dumps({"model": "classifier-model", "text": "Duplicate charge on invoice 42"}),
                env={**base_env, "AIDASH_SDK_MOCK_MODELS": mock_models},
                capture_output=True,
                text=True,
            )
            self.assertEqual(r3.returncode, 0, r3.stderr)
            self.assertEqual(json.loads(r3.stdout), {"category": "billing", "urgent": True})

            # Example 5: live App API GraphQL operations (Python)
            self.api.seen_operations.clear()
            ex5 = tmp / "ex5.py"
            ex5.write_text(blocks[4][1], encoding="utf-8")
            r5 = subprocess.run(
                [sys.executable, str(ex5)],
                input=json.dumps({"node": "node-alpha", "raw": "inv 42", "model": "classifier-model@1.0.0"}),
                env=base_env,
                capture_output=True,
                text=True,
            )
            self.assertEqual(r5.returncode, 0, r5.stderr)
            self.assertEqual(json.loads(r5.stdout), expected_live)
            self.assertTrue(expected_ops.issubset(set(self.api.seen_operations)), self.api.seen_operations)

            if HAS_DENO:
                # Example 2: pure TypeScript / Deno (zero --allow-* flags)
                ex2 = tmp / "ex2.ts"
                ex2.write_text(blocks[1][1], encoding="utf-8")
                r2 = subprocess.run(
                    ["deno", "run", "--no-remote", "--no-prompt", "--cached-only", str(ex2)],
                    input=json.dumps({"values": [2.0, 4.0, 6.0]}),
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(r2.returncode, 0, r2.stderr)
                self.assertEqual(
                    json.loads(r2.stdout),
                    {"count": 3, "min": 2, "max": 6, "sum": 12, "mean": 4},
                )

                # Example 4: mocked TypeScript model.generate
                ex4 = tmp / "ex4.ts"
                ex4.write_text(blocks[3][1], encoding="utf-8")
                r4 = subprocess.run(
                    [
                        "deno",
                        "run",
                        "--no-remote",
                        "--no-prompt",
                        "--cached-only",
                        "--allow-env=AIDASH_SDK_MOCK_MODELS",
                        "--import-map",
                        str(SDK_TS_MAP),
                        str(ex4),
                    ],
                    input=json.dumps({"model": "classifier-model", "text": "Duplicate charge on invoice 42"}),
                    env={**base_env, "AIDASH_SDK_MOCK_MODELS": mock_models},
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(r4.returncode, 0, r4.stderr)
                self.assertEqual(json.loads(r4.stdout), {"category": "billing", "urgent": True})

                # Example 6: live App API GraphQL operations (TypeScript / Deno)
                self.api.seen_operations.clear()
                ex6 = tmp / "ex6.ts"
                ex6.write_text(blocks[5][1], encoding="utf-8")
                r6 = subprocess.run(
                    [
                        "deno",
                        "run",
                        "--no-remote",
                        "--no-prompt",
                        "--cached-only",
                        "--allow-net=127.0.0.1",
                        "--allow-env=AIDASH_API_URL,AIDASH_APP_TOKEN,AIDASH_NODE,AIDASH_SDK_MOCK_MODELS",
                        "--import-map",
                        str(SDK_TS_MAP),
                        str(ex6),
                    ],
                    input=json.dumps({"node": "node-alpha", "raw": "inv 42", "model": "classifier-model@1.0.0"}),
                    env=base_env,
                    capture_output=True,
                    text=True,
                )
                self.assertEqual(r6.returncode, 0, r6.stderr)
                self.assertEqual(json.loads(r6.stdout), expected_live)
                self.assertTrue(expected_ops.issubset(set(self.api.seen_operations)), self.api.seen_operations)



class SkillRouterTests(unittest.TestCase):
    """The Router the Skill teaches starts work three times, then tells a person once."""

    def setUp(self) -> None:
        [(lang, source)] = _extract_example_blocks(
            SKILL_EXAMPLES_MD.with_name(SKILL_CONDITION_MD_NAME)
        )
        self.assertEqual(lang, "python")
        self.router: dict[str, Any] = {"__name__": "skill_router"}
        exec(compile(source, SKILL_CONDITION_MD_NAME, "exec"), self.router)  # noqa: S102
        self.record = {
            "id": "r1",
            "version": 1,
            "data": {"item": "INV-42", "state": "mismatch", "episode": 1},
        }
        self.notices: list[str] = []

        def query(collection: str, **options: Any) -> dict[str, Any]:
            condition = options["filter"]["condition"]
            found = condition["value"] == self.record["data"][condition["field"]]
            return {"records": [self.record] if found else []}

        def update(
            collection: str, record_id: str, version: int, patch: dict[str, Any], **_: Any
        ) -> None:
            self.assertEqual((record_id, version), (self.record["id"], self.record["version"]))
            self.record = {
                **self.record,
                "version": version + 1,
                "data": {**self.record["data"], **patch},
            }

        for target, name, stub in (
            (aidash.data.records, "query", query),
            (aidash.data.records, "update", update),
            (aidash, "notify", lambda title, body, **_: self.notices.append(title)),
        ):
            patcher = patch.object(target, name, stub)
            patcher.start()
            self.addCleanup(patcher.stop)

    def decide(self, event: dict[str, Any], kind: str = "watcher") -> dict[str, Any]:
        return self.router["decide"](event, kind)

    def test_a_fourth_piece_of_work_does_not_start_and_a_person_is_told_once(self) -> None:
        mismatch = {"item": "INV-42", "episode": 1, "expected": 100, "observed": 90}
        for attempt in range(3):
            action = self.decide(mismatch)
            self.assertEqual(action["action"], "task")
            self.assertEqual(action["key"], "INV-42")
            goal = action["conductor"]["goal"]
            self.assertTrue(goal.startswith(self.router["GOAL"]))
            # The same result may come again; it is still one try.
            for _ in range(2):
                self.decide(
                    {
                        "key": "INV-42",
                        "task_id": f"t{attempt}",
                        "goal": goal,
                        "status": "completed",
                    },
                    "conductor_result",
                )
        self.assertEqual(self.decide(mismatch), {"action": "act"})
        self.assertEqual(self.decide(mismatch), {"action": "act"})
        self.assertEqual(len(self.notices), 1)

    def test_an_observation_that_waited_starts_no_work_for_what_changed_since(self) -> None:
        waited = {"item": "INV-42", "episode": 1, "expected": 100, "observed": 90}
        for changed in (
            {"state": "fine"},
            {"state": "mismatch", "error": "the source did not answer"},
            {"state": "mismatch", "error": None, "episode": 2},
        ):
            with self.subTest(changed):
                self.record["data"].update(changed)
                self.assertEqual(self.decide(waited), {"action": "drop"})
        self.assertEqual(self.notices, [])
        self.assertEqual(self.decide({**waited, "episode": 2})["action"], "task")

    def test_a_result_after_the_item_is_fine_counts_no_try(self) -> None:
        self.record["data"]["state"] = "fine"
        self.decide({"key": "INV-42", "task_id": "t1", "goal": None}, "conductor_result")
        self.assertNotIn("tried", self.record["data"])

    def test_a_result_of_an_earlier_episode_counts_no_try(self) -> None:
        mismatch = {"item": "INV-42", "episode": 1, "expected": 100, "observed": 90}
        earlier = self.decide(mismatch)["conductor"]["goal"]
        self.record["data"]["episode"] = 2
        for attempt in range(3):
            self.decide(
                {"key": "INV-42", "task_id": f"t{attempt}", "goal": earlier}, "conductor_result"
            )
        self.assertNotIn("tried", self.record["data"])
        current = self.decide({**mismatch, "episode": 2})
        self.assertEqual(current["action"], "task")
        # A Goal somebody edited still counts, so the tries cannot go on for ever.
        for task, goal in (("t3", current["conductor"]["goal"]), ("t4", "Edited by a person.")):
            self.decide({"key": "INV-42", "task_id": task, "goal": goal}, "conductor_result")
        self.assertEqual(self.record["data"]["tried"], {"episode": 2, "tasks": ["t3", "t4"]})

    def test_another_expected_value_starts_with_three_tries_and_a_new_notice(self) -> None:
        # The item never became fine: the check only counted the episode up.
        started = 0
        earlier_goal: str | None = None
        for episode in (1, 2):
            self.record["data"]["episode"] = episode
            if earlier_goal is not None:
                for stale in range(2):
                    self.decide(
                        {"key": "INV-42", "task_id": f"stale-{stale}", "goal": earlier_goal},
                        "conductor_result",
                    )
                self.assertEqual(
                    self.record["data"]["tried"],
                    {"episode": 1, "tasks": ["t1", "t2", "t3"]},
                )
            mismatch = {"item": "INV-42", "episode": episode, "expected": 100 * episode}
            for _ in range(3):
                action = self.decide(mismatch)
                self.assertEqual(action["action"], "task")
                started += 1
                earlier_goal = action["conductor"]["goal"]
                self.decide(
                    {
                        "key": "INV-42",
                        "task_id": f"t{started}",
                        "goal": earlier_goal,
                    },
                    "conductor_result",
                )
            for _ in range(2):
                self.assertEqual(self.decide(mismatch), {"action": "act"})
            self.assertEqual(len(self.notices), episode)


if __name__ == "__main__":
    unittest.main()
