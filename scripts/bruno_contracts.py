#!/usr/bin/env python3
"""Render Bruno requests that hold every operation of the API to its own definition.

`aidash openapi` says which operations there are, what they take and what they answer. This file
says what has to happen: `STEPS` and `FAREWELL` are the journeys of three people, and
`refusals` derives for each operation who and what it must turn away. Statuses are written here
and never learned from a server. An operation without a journey step, or a status that the
definition does not document, stops the rendering, so a new operation cannot arrive unchecked.

    python3 scripts/bruno_contracts.py --binary target/debug/aidash
"""

import argparse
import base64
import dataclasses
import hashlib
import json
import pathlib
import shutil
import subprocess

ROOT = pathlib.Path(__file__).resolve().parents[1]
COLLECTION = ROOT / "server/tests/bruno"
METHODS = ("get", "head", "post", "put", "patch", "delete", "options")
ABSENT = "11111111-1111-4111-8111-111111111111"
# RFC 7636 binds the desktop grant to this verifier. The database that knows it lives for one run.
VERIFIER = "aidash-bruno-contract-verifier-aidash-bruno-contract"
CHALLENGE = base64.urlsafe_b64encode(hashlib.sha256(VERIFIER.encode()).digest()).rstrip(b"=").decode()
STATE = "aidash-bruno-contract-state-aidash-bruno-contract-state"
REDIRECT = "http://127.0.0.1:41234/callback"
REFRESH = "aidash_refresh_" + "n" * 43

COOKIE = {"Cookie": "{{session_cookie}}", "Origin": "{{browser_origin}}", "X-Aidash-CSRF": "{{csrf}}"}
WHO = {
    "nobody": {},
    "forged": {"Authorization": "Bearer aidash_desktop_" + "f" * 43},
    "owner": {"Authorization": "Bearer {{owner_token}}"},
    "member": {"Authorization": "Bearer {{member_token}}"},
    "stranger": {"Authorization": "Bearer {{stranger_token}}"},
    "browser": COOKIE,
    "browser without CSRF token": {name: value for name, value in COOKIE.items() if name != "X-Aidash-CSRF"},
    "browser on another origin": {**COOKIE, "Origin": "https://elsewhere.example"},
}
# What a path names unless a step says otherwise. `{id}` depends on the collection before it.
PARAMETERS = {
    "tenant": "{{tenant}}", "ws": "{{ws}}", "identity_id": "{{member}}", "token": "{{invitation}}", "name": "bruno",
    "harness": "claude_code", "session_id": "{{session}}", "task_id": "{{task}}", "run_id": "{{run}}", "run": "{{run}}",
    "activity_id": "{{activity}}", "claim_id": "{{claim}}", "artifact_id": "{{artifact}}", "file_id": "{{file}}",
    "ver": "1", "agent_id": "{{agent}}", "plugin_id": ABSENT, "slug": "books",
    "connections": "{{connection}}", "models": "{{model}}", "skills": "{{skill}}", "uploads": "{{upload}}",
    "files": "{{file}}", "notes": "{{note}}", "records": "{{record}}", "duties": "{{duty}}",
    "plugins": ABSENT, "scripts": ABSENT, "approvals": ABSENT, "improvements": ABSENT, "proposals": ABSENT,
    "mcp-clients": ABSENT, "exceptions": "{{exception}}", "images": ABSENT,
}
TENANT, WS = "/api/tenants/{tenant}", "/api/workspaces/{ws}"
TASK, OPEN = WS + "/tasks/{task_id}", {"task_id": "{{open_task}}", "run_id": "{{open_run}}"}
TUS = {"Tus-Resumable": "1.0.0"}


@dataclasses.dataclass
class Step:
    """One request, and the exact status that it has to get.

    `save` keeps values of the answer for later steps: a name and where `body` or `res` has it.
    `why` tells, for an operation that no step can complete, who else checks its success.
    `malformed` is how the operation refuses a body that is no JSON.
    """

    operation: str
    label: str
    status: int = 200
    body: object = None
    who: str = "owner"
    at: dict = dataclasses.field(default_factory=dict)
    query: str = ""
    headers: dict = dataclasses.field(default_factory=dict)
    media: str = "application/json"
    save: dict = dataclasses.field(default_factory=dict)
    checks: str = ""
    before: str = ""
    why: str = ""
    malformed: int = 400


def duty(trigger):
    return {"title": "Morning news", "goal": "Report what is new", "input": {}, "trigger": trigger, "connection_id": None,
            "poll_script_tool_id": None, "filter_script_tool_id": None, "coalesce_by_key": False,
            "initial_participants": 1, "max_concurrency": 2,
            "roster": [{"agent": {"agent_id": "{{agent}}", "agent_version": "{{agent_version}}"}, "count": 1}]}


DAILY = duty({"trigger_kind": "schedule", "trigger_config": {
    "kind": "cron", "expression": "0 7 * * *", "time_zone": "Asia/Tokyo"}})
PUSHED = duty({"trigger_kind": "webhook", "trigger_config": {}})
AGENT = {"name": "Reader", "description": "Reads", "instructions": "Read.",
         "engine": {"kind": "internal_model", "model_id": "{{model}}"}, "skill_ids": ["{{skill}}"], "plugin_ids": [],
         "removed_default_tools": []}
CONNECTION = {"name": "Router", "provider": "openrouter", "destinations": ["openrouter.ai"], "operations": ["inference"],
              "workspace_scope": {"kind": "all"}}
SCRIPT = {"name": "count-words", "description": "Counts words", "language": "python", "replay": "read_only",
          "source": "print(1)", "input_schema": {"type": "object"}, "output_schema": {"type": "integer"},
          "examples": [{"name": "one", "input": {}, "expected_output": 1}]}
TASK_BODY = {"request": "Read one more page", "initial_participants": 1, "max_concurrency": 1}
DELIVERY = {"external_event_key": "one", "payload": {"page": 1}}
POLICY = {"max_hops": 4, "equivalents": [["book", "volume"]], "rejected": []}
NOTE = {"title": "House style", "body": "Short sentences.", "tags": ["style"]}
UPLOAD = {**TUS, "Upload-Length": "12", "Upload-Metadata": "filetype dGV4dC9wbGFpbg=="}
UPLOAD_ID = 'res.getHeader("location").split("/").pop()'
DISCLOSED = {"history_disclosure_accepted": True}
COOKIE_JAR = """const jar = [].concat(res.getHeader("set-cookie") || []).map(line => line.split(";")[0]);
const pick = name => jar.find(pair => pair.startsWith(name + "=")) || "";"""


def sign_in(callback):
    """A browser signs in through the real issuer: start, the issuer's page and the callback."""
    return [
        Step("POST /auth/oidc/start", f"A browser starts to sign in for the {callback.status} callback", who="nobody",
             body={"return_to": "/"}, headers={"Origin": "{{browser_origin}}"},
             save={"authorization_url": "body.authorization_url", "login_cookie": 'pick("aidash-login")'}),
        Step("", "The issuer signs the person in", 307, who="nobody", at={"url": "{{authorization_url}}&login_hint=owner"},
             save={"code": 'new URLSearchParams(res.getHeader("location").split("?")[1]).get("code")',
                   "state": 'new URLSearchParams(res.getHeader("location").split("?")[1]).get("state")'}),
        callback,
    ]


SESSION = {"session_cookie": '[pick("aidash-session"), pick("aidash-csrf")].join("; ")',
           "csrf": 'pick("aidash-csrf").split("=")[1]'}
STEPS = [
    # What anybody may ask.
    Step("GET /health", "The server says that it is up", who="nobody", checks='expect(body.status).to.equal("ok");'),
    Step("GET /api/scaling/worker-demand", "The autoscaler reads the demand", who="nobody"),
    Step("GET /auth/config", "The sign-in page learns how to sign in", who="nobody",
         checks='expect(body.enabled).to.equal(true); expect(body.provider).to.equal("oidc");'),
    Step("POST /auth/oidc/start", "Another origin cannot start a sign-in", 401, {"return_to": "/"}, who="nobody",
         headers={"Origin": "https://elsewhere.example"}),
    Step("GET /auth/oidc/callback", "A callback without a state is refused", 401, who="nobody"),
    Step("POST /auth/oidc/callback", "A callback of another browser is refused", 401, {"state": "a", "code": "b"},
         who="nobody", headers={"Origin": "{{browser_origin}}"}),
    *sign_in(Step("POST /auth/oidc/callback", "The page posts the code", 303, {"state": "{{state}}", "code": "{{code}}"},
                  who="nobody", headers={"Origin": "{{browser_origin}}", "Cookie": "{{login_cookie}}"},
                  save={"first_cookie": SESSION["session_cookie"]})),
    *sign_in(Step("GET /auth/oidc/callback", "The issuer sends the browser back", 303, who="nobody",
                  query="state={{state}}&code={{code}}", headers={"Cookie": "{{login_cookie}}"}, save=SESSION)),
    Step("GET /auth/oidc/callback", "A code works once", 401, who="nobody", query="state={{state}}&code={{code}}",
         headers={"Cookie": "{{login_cookie}}"}),
    Step("POST /auth/activity", "The browser reports activity", 204, {}, who="browser"),
    Step("GET /auth/connections/callback", "An authorization that nobody began is refused", 401, query="state=a&code=b",
         why="identity/tests.rs grants an MCP Connection against a test authorization server"),
    Step("POST /auth/backchannel-logout", "A forged logout token is refused", 422, "logout_token=e30.e30.e30", who="nobody",
         media="application/x-www-form-urlencoded", why="identity/tests.rs signs a logout token as the issuer"),
    # Aidash Desktop.
    Step("POST /auth/desktop/start", "Desktop asks for consent", who="nobody",
         body={"redirect_uri": REDIRECT, "state": STATE, "code_challenge": CHALLENGE},
         save={"consent": 'body.authorization_url.split("request=")[1].split("&")[0]'}),
    Step("GET /auth/desktop/authorize", "The person sees what Desktop asks for", who="browser", query="request={{consent}}"),
    Step("POST /auth/desktop/authorize", "The person agrees", 303, "request={{consent}}&csrf={{csrf}}", who="browser",
         media="application/x-www-form-urlencoded",
         save={"grant": 'new URLSearchParams(res.getHeader("location").split("?")[1]).get("code")'}),
    Step("POST /auth/desktop/exchange", "Desktop trades the grant for its tokens", who="nobody",
         body={"code": "{{grant}}", "state": STATE, "verifier": VERIFIER, "redirect_uri": REDIRECT},
         save={"refresh": "body.refresh_token"}),
    Step("POST /auth/desktop/refresh", "Desktop renews its tokens", who="nobody",
         body={"refresh_token": "{{refresh}}", "next_token": REFRESH}),
    Step("POST /auth/desktop/revoke", "Desktop signs out", 204, {"refresh_token": REFRESH}, who="nobody"),
    Step("GET /.well-known/oauth-authorization-server", "An MCP client discovers the authorization server", who="nobody",
         checks="expect(body.client_id_metadata_document_supported).to.equal(true);"),
    Step("GET /.well-known/oauth-protected-resource", "An MCP client discovers the protected resource", who="nobody",
         checks='expect(body.resource.endsWith("/mcp")).to.equal(true);'),
    Step("GET /.well-known/oauth-protected-resource/mcp", "An MCP client discovers the /mcp resource metadata", who="nobody",
         checks='expect(body.resource.endsWith("/mcp")).to.equal(true);'),
    Step("GET /oauth/authorize", "A non-HTTPS Client ID Metadata Document is refused", 422, who="nobody",
         query=f"response_type=code&code_challenge_method=S256&client_id=http://127.0.0.1/client.json&redirect_uri={REDIRECT}&code_challenge={CHALLENGE}",
         why="identity/mcp_oauth/tests.rs signs in over a TLS Client ID Metadata Document"),
    Step("GET /oauth/consent", "An unknown MCP consent request is refused", 401, who="browser", query=f"request={ABSENT}",
         why="identity/mcp_oauth/tests.rs renders and approves per-session Tenant consent"),
    Step("POST /oauth/consent", "Submitting an unknown MCP consent request is refused", 401,
         f"request={ABSENT}&csrf={{{{csrf}}}}&decision=allow", who="browser", media="application/x-www-form-urlencoded",
         why="identity/mcp_oauth/tests.rs submits allow and deny consent decisions"),
    Step("POST /oauth/token", "An unknown MCP authorization code is refused", 400,
         f"grant_type=authorization_code&code=absent&client_id=https://client.example/mcp.json&redirect_uri={REDIRECT}&code_verifier={VERIFIER}",
         who="nobody", media="application/x-www-form-urlencoded", checks='expect(body.error).to.equal("invalid_grant");',
         why="identity/mcp_oauth/tests.rs exchanges authorization codes and rotates refresh tokens"),
    Step("POST /oauth/revoke", "Revoking an unknown MCP token succeeds", 200, "token=aidash_mcpr_" + "n" * 43, who="nobody",
         media="application/x-www-form-urlencoded"),
    Step("POST /mcp", "An unauthenticated MCP call gets the discovery challenge", 401,
         {"jsonrpc": "2.0", "id": 1, "method": "initialize"}, who="nobody",
         checks='expect(res.getHeader("www-authenticate")).to.include("/.well-known/oauth-protected-resource/mcp");',
         why="mcp/tests.rs and http/tests.rs run Streamable HTTP /mcp with an OAuth aidash_mcp_ token"),
    Step("POST /mcp", "A Desktop token cannot enter /mcp", 401, {"jsonrpc": "2.0", "id": 1, "method": "initialize"}, who="owner"),
    Step("GET /mcp", "An unauthenticated MCP stream gets the discovery challenge", 401, who="nobody",
         checks='expect(res.getHeader("www-authenticate")).to.include("/.well-known/oauth-protected-resource/mcp");',
         why="mcp/tests.rs opens the GET /mcp SSE stream with an active Mcp-Session-Id"),
    Step("DELETE /mcp", "An unauthenticated MCP close gets the discovery challenge", 401, who="nobody",
         checks='expect(res.getHeader("www-authenticate")).to.include("/.well-known/oauth-protected-resource/mcp");',
         why="mcp/tests.rs terminates an active Mcp-Session-Id with DELETE /mcp"),
    # A Tenant and who is in it.
    Step("GET /api/session", "The owner reads who they are", save={"personal": "body.default_tenant_id"},
         checks='expect(body.subscription_harnesses).to.be.an("array");'),
    Step("GET /api/mcp-clients", "The owner lists their authorized MCP clients", checks="expect(body).to.eql([]);"),
    Step("PATCH /api/mcp-clients/{id}", "An unknown MCP client session is absent", 404,
         {"selected_tenant_ids": ["{{personal}}"]},
         why="identity/mcp_oauth/tests.rs updates and validates per-session Tenant grants"),
    Step("DELETE /api/mcp-clients/{id}", "An unknown MCP client session cannot be removed", 404,
         why="identity/mcp_oauth/tests.rs revokes an active MCP client session and its protocol sessions"),
    Step("GET /api/tenants", "The owner lists their Tenants", checks="expect(body.length).to.equal(2);"),
    Step("GET /api/tenants", "A stranger lists only their own Tenant", who="stranger",
         checks='expect(body.map(tenant => tenant.id)).to.not.include(bru.getVar("tenant") || bru.getEnvVar("tenant"));'),
    Step("GET /api/workspaces", "The owner lists their Workspaces"),
    Step("GET /api/inbox", "The owner's inbox"),
    Step("POST /api/tenants", "The owner makes another Tenant", body={"label": "Spare"}, save={"spare_tenant": "body.tenant.id"}),
    Step("GET " + TENANT, "The owner reads the Tenant"),
    Step("PATCH " + TENANT, "The owner renames the Tenant", body={"label": "Library"},
         checks='expect(body.label).to.equal("Library");'),
    Step("PATCH " + TENANT, "The owner turns MCP clients off for the Shared Tenant", body={"mcp_clients_enabled": False},
         checks="expect(body.mcp_clients_enabled).to.equal(false);"),
    Step("PATCH " + TENANT, "The owner turns MCP clients back on", body={"mcp_clients_enabled": True},
         checks="expect(body.mcp_clients_enabled).to.equal(true);"),
    Step("GET " + TENANT + "/workspaces", "The owner lists the Tenant's Workspaces"),
    Step("POST " + TENANT + "/workspaces", "The owner opens a closed room", body={"label": "Aside", "access_mode": "restricted"},
         save={"aside": "body.id"}),
    Step("POST " + TENANT + "/invitations", "The owner invites somebody", body={"role": "member", **DISCLOSED},
         save={"invitation": "body.token"}),
    Step("GET /api/invitations/{token}", "The invited person reads the invitation", who="member"),
    Step("POST /api/invitations/{token}/accept", "The invited person accepts", body=DISCLOSED, who="member"),
    Step("GET " + TENANT + "/members", "The owner lists the Members", checks="expect(body.length).to.equal(2);"),
    Step("PATCH " + TENANT + "/members/{identity_id}", "The owner makes the Member an administrator", body={"role": "admin"}),
    Step("PATCH " + TENANT + "/members/{identity_id}", "The owner takes that back", body={"role": "member"}),
    Step("PATCH " + TENANT, "A Member cannot rename the Tenant", 403, {"label": "Mine"}, who="member"),
    Step("GET " + WS, "A Member does not find a Workspace that they are not in", 404, who="member", at={"ws": "{{aside}}"}),
    Step("POST " + WS + "/members", "The owner adds the Member to the closed room", body={"identity_id": "{{member}}", **DISCLOSED},
         at={"ws": "{{aside}}"}),
    Step("GET " + WS, "The Member opens it now", who="member", at={"ws": "{{aside}}"}),
    Step("DELETE " + WS + "/members/{identity_id}", "The owner removes the Member again", 204, at={"ws": "{{aside}}"}),
    Step("POST " + WS + "/join", "A Member cannot let themselves in", 403, DISCLOSED, who="member", at={"ws": "{{aside}}"}),
    Step("POST " + WS + "/join", "An administrator can", body=DISCLOSED, at={"ws": "{{aside}}"}),
    Step("GET " + WS, "The owner reads the Workspace"),
    Step("PATCH " + WS, "The owner renames the Workspace", body={"label": "Reading room"},
         checks='expect(body.label).to.equal("Reading room");'),
    Step("GET " + WS + "/members", "The owner lists who can read the Workspace"),
    # The Registry of the Tenant.
    Step("POST " + TENANT + "/connections", "The owner prepares a Connection", body=CONNECTION, save={"connection": "body.id"},
         checks='expect(body.state).to.equal("pending");'),
    Step("POST " + TENANT + "/connections/{id}/secret", "The owner gives its key", body={"credential": "bruno-write-only-key"},
         checks='expect(body.state).to.equal("active"); expect(JSON.stringify(body)).to.not.include("bruno-write-only-key");'),
    Step("PATCH " + TENANT + "/connections/{id}", "The owner renames the Connection", body={"name": "router-two"}),
    Step("GET " + TENANT + "/connections", "The owner lists the Connections"),
    Step("POST " + TENANT + "/connections", "The owner prepares a second Connection", body={**CONNECTION, "name": "Spare"},
         save={"spare_connection": "body.id"}),
    Step("DELETE " + TENANT + "/connections/{id}", "The owner removes the second one", 204, at={"id": "{{spare_connection}}"}),
    Step("PUT " + TENANT + "/secrets/{name}", "The owner stores a secret",
         body={"expected_revision": 0, "value": "bruno-write-only-value", "hosts": ["api.example.com"]},
         checks='expect(JSON.stringify(body)).to.not.include("bruno-write-only-value");'),
    Step("GET " + TENANT + "/secrets", "The owner lists the secrets",
         checks='expect(JSON.stringify(body)).to.not.include("bruno-write-only-value");'),
    Step("POST " + TENANT + "/models", "The owner adds a Model", save={"model": "body.id"},
         body={"label": "Sonnet", "slug": "anthropic/claude-sonnet-5-6",
               "source": {"kind": "connection", "connection_id": "{{connection}}"}}),
    Step("POST " + TENANT + "/models", "The owner adds a second Model", save={"spare_model": "body.id"},
         body={"label": "Haiku", "slug": "anthropic/claude-haiku-5-5",
               "source": {"kind": "connection", "connection_id": "{{connection}}"}}),
    Step("GET " + TENANT + "/models", "The owner lists the Models"),
    Step("DELETE " + TENANT + "/models/{id}", "The owner removes the second Model", 204, at={"id": "{{spare_model}}"}),
    Step("POST " + TENANT + "/skills", "The owner writes a Skill", save={"skill": "body.id"},
         body={"name": "Cite", "description": "Cites pages", "instructions": "Cite."}),
    Step("POST " + TENANT + "/skills", "The owner writes a second Skill", save={"spare_skill": "body.id"},
         body={"name": "Count", "description": "Counts pages", "instructions": "Count."}),
    Step("PATCH " + TENANT + "/skills/{id}", "The owner edits the Skill", body={"description": "Cites chapters"},
         checks='expect(body.instructions).to.equal("Cite.");'),
    Step("GET " + TENANT + "/skills", "The owner lists the Skills"),
    Step("DELETE " + TENANT + "/skills/{id}", "The owner removes the second Skill", 204, at={"id": "{{spare_skill}}"}),
    Step("POST " + TENANT + "/agents", "The owner makes an Agent", body=AGENT, save={"spare_agent": "body.id"}),
    Step("PATCH " + TENANT + "/agents/{agent_id}", "The owner edits the Agent", body={"instructions": "Read twice."},
         at={"agent_id": "{{spare_agent}}"}, checks='expect(body.name).to.equal("Reader");'),
    Step("GET " + TENANT + "/agents", "The owner lists the Agents"),
    Step("DELETE " + TENANT + "/agents/{agent_id}", "The owner removes the Agent", 204, at={"agent_id": "{{spare_agent}}"}),
    Step("GET " + TENANT + "/plugins", "The owner lists the Plugins"),
    Step("POST " + TENANT + "/plugins", "A Plugin that is no Artifact here is refused", 404,
         {"source": {"kind": "artifact", "artifact_id": ABSENT, "version": 1}, "workspace_id": "{{ws}}"},
         why="registry/tests.rs pins, tries and enables a Plugin"),
    *(Step(f"POST {TENANT}/plugins/{{id}}/{action}", "An unknown Plugin is absent", 404, body,
           why="registry/tests.rs pins, tries and enables a Plugin")
      for action, body in [("enable", {"keeps_data": False}), ("disable", {})]),
    Step("POST " + TENANT + "/plugins/{id}/test", "An unknown Plugin cannot be tried", 404, {"components": [], "calls": []},
         why="registry/tests.rs pins, tries and enables a Plugin"),
    Step("GET " + TENANT + "/scripts", "The owner lists the Scripts"),
    Step("POST " + TENANT + "/scripts", "Without a Runner no Script can be tried", 503, SCRIPT,
         why="registry/tests.rs registers and invokes a Script on a test Runner"),
    # The Script is looked for before the body is read.
    *(Step(f"{method} {TENANT}/scripts/{{id}}", "An unknown Script is absent", 404, body, malformed=404,
           why="registry/tests.rs registers and invokes a Script on a test Runner")
      for method, body in [("PATCH", {"description": "Counts"}), ("DELETE", None)]),
    Step("GET " + TENANT + "/configurator/status", "The owner asks for the Configurator"),
    Step("PUT " + TENANT + "/configurator/model", "The owner sets its Model", body={"model_id": "{{model}}"},
         checks='expect(body.engine).to.eql({label: "Sonnet", payer: "tenant"});'),
    Step("PUT " + TENANT + "/configurator/model", "The owner leaves it to the accounts again", body={"model_id": None},
         checks="expect(body.tenant_model_id).to.equal(null);"),
    Step("GET " + TENANT + "/configurator/sessions", "The owner lists the conversations"),
    Step("POST " + TENANT + "/configurator/sessions", "The owner begins a conversation", body={"title": "Set up"},
         save={"session": "body.session.id"}),
    Step("GET " + TENANT + "/configurator/sessions/{session_id}", "The owner reads the conversation"),
    # Dependency policy, audit log, and custom OCI images (ADR 0295).
    Step("GET " + TENANT + "/dependency-policy", "The owner reads the dependency policy",
         checks='expect(body.revision).to.equal(0);'),
    Step("PUT " + TENANT + "/dependency-policy", "The owner tightens the dependency policy",
         body={"expected_revision": 0, "policy": {"inspect_before_install": False, "require_known_licenses": True,
               "banned_licenses": ["AGPL-3.0-only"], "banned_packages": [], "blocked_advisories": []}},
         checks='expect(body.revision).to.equal(1);'),
    Step("GET " + TENANT + "/dependency-policy/toml", "The owner exports the dependency policy as TOML",
         checks='expect(body.toml).to.include("AGPL-3.0-only");'),
    Step("POST " + TENANT + "/dependency-policy/toml", "The owner imports the dependency policy TOML",
         body={"expected_revision": 1, "toml": 'require_known_licenses = true\nbanned_licenses = ["AGPL-3.0-only"]\n'},
         checks='expect(body.revision).to.equal(2);'),
    Step("POST " + TENANT + "/dependency-policy/exceptions", "The owner grants a scoped exception",
         before='bru.setVar("exception_expires", new Date(Date.now() + 30 * 86400 * 1000).toISOString());',
         body={"rule": {"kind": "license", "id": "AGPL-3.0-only"},
               "scope": {"subject": "agent_plugin", "target": {"kind": "package", "ecosystem": "npm", "name": "example"}},
               "reason": "Contract test exception", "expires_at": "{{exception_expires}}"},
         save={"exception": "body.id"}),
    Step("DELETE " + TENANT + "/dependency-policy/exceptions/{id}", "The owner revokes the scoped exception", 204),
    Step("GET " + TENANT + "/audit", "The owner reads the Tenant audit log",
         checks='expect(body.events).to.be.an("array");'),
    Step("GET " + TENANT + "/images", "The owner lists Tenant custom images",
         checks='expect(body.images).to.be.an("array");'),
    Step("POST " + TENANT + "/images", "Without custom images enabled, registration is refused", 503,
         {"name": "python-ml", "reference": "ghcr.io/example/python-ml:1"},
         why="inspection/tests.rs registers, inspects, and approves custom images"),
    Step("GET " + TENANT + "/images/{id}", "An unknown image is absent", 404,
         why="inspection/tests.rs registers, inspects, and approves custom images"),
    Step("DELETE " + TENANT + "/images/{id}", "An unknown image cannot be deleted", 404,
         why="inspection/tests.rs registers, inspects, and approves custom images"),
    Step("POST " + TENANT + "/images/{id}/retry", "An unknown image cannot be retried", 404, {},
         why="inspection/tests.rs registers, inspects, and approves custom images"),
    Step("GET " + TENANT + "/images/{id}/inspection", "An unknown image has no inspection", 404,
         why="inspection/tests.rs registers, inspects, and approves custom images"),
    Step("GET " + TENANT + "/images/{id}/sbom", "An unknown image has no SBOM", 404,
         why="inspection/tests.rs registers, inspects, and approves custom images"),
    Step("POST " + TENANT + "/images/{id}/recheck", "An unknown image cannot be rechecked", 404, {},
         why="inspection/tests.rs registers, inspects, and approves custom images"),
    Step("GET " + WS + "/images", "The owner lists selectable Workspace images",
         checks='expect(body.images).to.be.an("array");'),
    Step("PUT " + WS + "/images/{id}/approval", "An unknown image cannot be approved", 404,
         {"digest": "sha256:" + "a" * 64, "acknowledge": []},
         why="inspection/tests.rs approves custom images per Workspace"),
    Step("DELETE " + WS + "/images/{id}/approval", "An unknown image approval is absent", 404,
         why="inspection/tests.rs withdraws Workspace image approvals"),
    # The other Tenant has no Model, so that this calls nobody. http/configurator/tests.rs answers with a scripted engine.
    Step("POST " + TENANT + "/configurator/sessions", "The owner begins one in the other Tenant", body={"title": "Set up"},
         at={"tenant": "{{spare_tenant}}"}, save={"spare_session": "body.session.id"}),
    Step("POST " + TENANT + "/configurator/sessions/{session_id}/messages", "It tells what has to come first", body={"prompt": "Make an Agent"},
         at={"tenant": "{{spare_tenant}}", "session_id": "{{spare_session}}"},
         checks='expect(body.messages.map(message => message.author_kind)).to.eql(["person", "system"]);'),
    # Accounts of a person are for their Personal Tenant.
    Step("GET " + TENANT + "/external-agent-profiles", "The owner lists their External Agent accounts", at={"tenant": "{{personal}}"}),
    Step("GET " + TENANT + "/external-agent-profiles", "A Shared Tenant has no such accounts", 403),
    Step("POST " + TENANT + "/external-agent-profiles/{harness}/sign-in", "Without a Runner nobody can sign in", 422, {},
         at={"tenant": "{{personal}}"}, why="acp/tests.rs signs in on a test Runner"),
    Step("POST " + TENANT + "/external-agent-profiles/{harness}/sign-in", "Without a Runner nobody can sign in to Antigravity", 422, {},
         at={"tenant": "{{personal}}", "harness": "antigravity"}, why="acp/tests.rs signs in on a test Runner"),
    Step("POST " + TENANT + "/external-agent-profiles/{harness}/callback", "Nobody began the sign-in that this would end", 404,
         {"callback_url": "http://localhost:1/callback?code=a&state=b"}, at={"tenant": "{{personal}}"},
         why="acp/tests.rs signs in on a test Runner"),
    Step("DELETE " + TENANT + "/external-agent-profiles/{harness}", "An account that is not there is absent", 404,
         at={"tenant": "{{personal}}"}, why="acp/tests.rs signs in on a test Runner"),
    Step("GET " + TENANT + "/plan-connections/chatgpt", "The owner looks for their ChatGPT plan", at={"tenant": "{{personal}}"}),
    Step("GET " + TENANT + "/plan-connections/chatgpt", "A Shared Tenant uses nobody's plan", 403),
    Step("PUT " + TENANT + "/plan-connections/chatgpt", "The owner begins to connect it", body={"step": "authorize"},
         at={"tenant": "{{personal}}"}),
    Step("DELETE " + TENANT + "/plan-connections/chatgpt", "There is no plan to disconnect", 404, {"expected_revision": 0},
         at={"tenant": "{{personal}}"}, why="identity/tests.rs connects and disconnects a plan"),
    # What a Workspace may use.
    *(Step(f"GET {WS}/{what}", f"A Member lists the {what} of the Workspace", who="member")
      for what in ("connections", "models", "agents", "skills", "plugins", "scripts")),
    Step("POST " + WS + "/scripts/{id}/invoke", "An unknown Script is absent", 404,
         {"version": "1.0.0", "input": {}, "idempotency_key": "one"},
         why="registry/tests.rs registers and invokes a Script on a test Runner"),
    Step("GET " + WS + "/plugin-data/{agent_id}/{plugin_id}", "An unknown Plugin has no data", 404,
         why="registry/tests.rs keeps a Plugin's data"),
    Step("PUT " + WS + "/plugin-data/{agent_id}/{plugin_id}", "An unknown Plugin keeps no data", 404,
         {"files": [], "expected_version": 0}, why="registry/tests.rs keeps a Plugin's data"),
    # Files.
    Step("OPTIONS " + WS + "/uploads", "The client asks for the upload protocol", 204,
         checks='expect(res.getHeader("tus-version")).to.equal("1.0.0");'),
    Step("POST " + WS + "/uploads", "The owner begins an upload", 201, headers=UPLOAD, save={"upload": UPLOAD_ID}),
    Step("HEAD " + WS + "/uploads/{id}", "Nothing of it has arrived", headers=TUS,
         checks='expect(String(res.getHeader("upload-offset"))).to.equal("0");'),
    Step("PATCH " + WS + "/uploads/{id}", "The owner sends all of it", 204, "Chapter one.", media="application/offset+octet-stream",
         headers={**TUS, "Upload-Offset": "0"}, checks='expect(String(res.getHeader("upload-offset"))).to.equal("12");'),
    Step("POST " + WS + "/uploads", "The owner begins a second upload", 201, headers=UPLOAD, save={"spare_upload": UPLOAD_ID}),
    Step("DELETE " + WS + "/uploads/{id}", "The owner gives it up", 204, headers=TUS, at={"id": "{{spare_upload}}"}),
    Step("POST " + WS + "/files", "The upload becomes a file", body={"upload_id": "{{upload}}", "path": "book/one.txt"},
         save={"file": "body.id"}),
    Step("GET " + WS + "/files", "The owner lists the files"),
    Step("GET " + WS + "/files/{file_id}/versions/{ver}/content", "The owner reads the file",
         checks='expect(res.getBody()).to.equal("Chapter one."); expect(res.getHeader("content-disposition")).to.equal("attachment");'),
    # A Task that has met its Goal.
    Step("GET " + WS + "/tasks", "The owner lists the Tasks"),
    Step("GET " + TASK, "The owner reads the finished Task", checks='expect(body.status).to.equal("completed");'),
    Step("GET " + TASK + "/timeline", "The owner reads its whole story"),
    Step("GET " + TASK + "/activities/{activity_id}", "The owner reads what a Run did"),
    Step("GET " + TASK + "/artifacts", "The owner lists what it published", checks="expect(body.length).to.equal(1);"),
    Step("GET " + WS + "/artifacts/{artifact_id}/versions/{ver}/content", "The owner reads what it published",
         checks='expect(res.getBody()).to.include("Axum");'),
    Step("GET " + TASK + "/claims", "The owner lists the Work Claims", checks="expect(body.length).to.equal(1);"),
    Step("GET " + TASK + "/candidates", "The owner lists the submissions",
         checks='expect(body.map(candidate => candidate.status)).to.eql(["accepted"]);'),
    Step("GET " + TASK + "/judgments", "The owner lists the judgments", checks="expect(body.length).to.equal(1);"),
    Step("GET " + TASK + "/messages", "The owner reads the Thread"),
    Step("GET " + TASK + "/messages", "The owner reads the Board", query="view=board"),
    Step("GET " + TASK + "/events", "The owner asks once for its events"),
    Step("GET " + WS + "/events", "The owner asks once for the Workspace's events"),
    Step("GET " + WS + "/usage", "The owner reads what it has cost"),
    Step("GET " + WS + "/monitoring", "The owner looks at the Workspace's Runs", query="window_minutes=60"),
    Step("GET " + WS + "/approvals", "Nothing waits for approval"),
    *(Step(f"POST {WS}/approvals/{{id}}{tail}", "An unknown Approval is absent", 404,
           {"kind": "operation", "operation_id": ABSENT, "resolution": "stop"},
           why="tasks/tests.rs answers the consent and the operation that a Run waits for") for tail in ("", "/respond")),
    *(Step(f"{method} {scope}/{collection}/{{id}}", f"An unknown {kind} is absent", 404, body,
           why=f"resources/tests.rs exercises {flow} from a Run")
      for scope, collection, kind, flow in [
          (TASK, "proposals", "Task proposal", "a Task proposal"),
          (TASK, "improvements", "improvement", "the review of an improvement"),
          (TENANT, "improvements", "improvement to the registry", "the promotion of a registry proposal")]
      for method, body in [("GET", None), ("POST", {"decline": True})]),
    # Only a Run works on a Task, so a person's credential must not.
    *(Step(f"POST {TASK}/{what}", "A person cannot act as a Run", 401, body,
           why="tasks/tests.rs works with a Run's credential") for what, body in [
        ("claims", {"resource_kind": "page", "resource_key": "one", "input_version": "1"}),
        ("claims/{claim_id}/renew", {"claim_generation": 1, "progress_fingerprint": "sha256:" + "a" * 64}),
        ("claims/{claim_id}/release", {"claim_generation": 1}),
        ("artifacts", {"upload_id": ABSENT, "name": "mine.md"}),
        ("candidates", {"goal_revision": 1, "answer_text": "Mine", "artifact_versions": []})]),
    # A Task that nobody works on yet, because no Worker is there.
    Step("POST " + WS + "/tasks", "The owner starts a Task", body=TASK_BODY, save={"open_task": "body.id"}),
    Step("GET " + TASK, "The owner finds its Run", at=OPEN, save={"open_run": "body.runs[0].id"}),
    Step("POST " + TASK + "/messages", "The owner adds a word", body={"body": "Mention the author."}, at=OPEN),
    Step("POST " + TASK + "/goal", "The owner changes the Goal", body={"text": "Read two pages", "expected_revision": 1}, at=OPEN,
         checks="expect(body.revision).to.equal(2);"),
    Step("POST " + TASK + "/goal", "A stale change of the Goal is refused", 422, {"text": "Read none", "expected_revision": 1}, at=OPEN),
    Step("POST " + TASK + "/runs/{run_id}/redo", "The owner lets the Agent start over", body={}, at=OPEN,
         save={"open_run": "body.new_run_id"}),
    Step("POST " + TASK + "/runs/{run_id}/pause", "The owner pauses the new Run", body={}, at=OPEN),
    Step("POST " + TASK + "/runs/{run_id}/resume", "The owner resumes the new Run", body={}, at=OPEN),
    Step("POST " + TASK + "/runs/{run_id}/stop", "The owner stops the new Run", body={}, at=OPEN),
    Step("POST " + TASK + "/runs/{run_id}/stop", "A Run that ended cannot be stopped", 422, {}),
    Step("POST " + TASK + "/runs/{run_id}/alerts/acknowledge", "The owner has seen the Run's alert", body={"kind": "run_stalled"}, at=OPEN),
    Step("POST " + TASK + "/stop", "The owner stops the Task", body={}, at=OPEN, checks='expect(body.status).to.equal("stopped");'),
    # What a Workspace remembers.
    Step("PATCH " + WS + "/memory/policy", "The owner sets the memory policy", body=POLICY,
         checks="expect(body.max_hops).to.equal(4);"),
    Step("PATCH " + WS + "/memory/policy", "A Member cannot change the policy", 403, {**POLICY, "max_hops": 5}, who="member"),
    Step("GET " + WS + "/memory/policy", "A Member reads the saved policy", who="member",
         checks=f"expect(body).to.eql({json.dumps(POLICY)});"),
    Step("POST " + WS + "/memory/notes", "The owner writes a note", body=NOTE, save={"note": "body.id"}),
    Step("PATCH " + WS + "/memory/notes/{id}", "The owner edits the note",
         body={**NOTE, "body": "Very short sentences.", "expected_revision": 1}),
    Step("PATCH " + WS + "/memory/notes/{id}", "A stale edit is refused", 409, {**NOTE, "expected_revision": 1}),
    Step("GET " + WS + "/memory/notes", "The owner lists the notes"),
    Step("GET " + WS + "/memory/search", "The owner searches the notes", query="q=sentences",
         checks='expect(body.notes.map(note => note.id)).to.include(bru.getVar("note"));'),
    Step("POST " + WS + "/memory/search", "The owner searches with a body", body={"query": "sentences"}),
    Step("POST " + WS + "/collections", "The owner makes a Collection", body={
        "label": "Books", "slug": "books", "rules": [{"field_path": "title", "kind": "required"}]}),
    Step("GET " + WS + "/collections", "The owner lists the Collections"),
    Step("POST " + WS + "/collections/{slug}/records", "The owner adds a record", save={"record": "body.id"},
         body={"data": {"title": "Emma"}, "expected_version": 0, "idempotency_key": "one"}),
    Step("POST " + WS + "/collections/{slug}/records", "A record that breaks a rule is refused", 422,
         {"data": {"year": 1815}, "expected_version": 0, "idempotency_key": "two"}),
    Step("PATCH " + WS + "/collections/{slug}/records/{id}", "The owner completes the record",
         body={"patch": {"year": 1815}, "expected_version": 1, "idempotency_key": "three"},
         checks='expect(body.data).to.eql({title: "Emma", year: 1815});'),
    Step("GET " + WS + "/collections/{slug}/records", "The owner lists the records"),
    # Duties.
    Step("POST " + WS + "/duties", "The owner drafts a Duty", body=DAILY, save={"duty": "body.id"}),
    Step("POST " + WS + "/duties/{id}/enable", "The owner enables it", body=DAILY, checks='expect(body.status).to.equal("enabled");'),
    Step("POST " + WS + "/duties/{id}/takeover", "Nobody takes it from a Requester who is still there", 409, {}, who="member",
         why="resources/tests.rs takes over the Duty of a person who left"),
    Step("POST " + WS + "/duties/{id}/advance-consents", "The Requester consents in advance", body={
        "connection_id": "{{connection}}", "destination": "openrouter.ai", "operation": "inference", "target": "books",
        "expires_at": "{{tomorrow}}"}),
    Step("POST " + WS + "/duties/{id}/stop", "The owner stops it", body={}),
    Step("GET " + WS + "/duties", "The owner lists the Duties"),
    Step("POST " + WS + "/duties", "The owner drafts a Duty for a webhook", body=PUSHED, save={"hook": "body.id"}),
    Step("POST " + WS + "/duties/{id}/enable", "The owner gets its signing secret once", body=PUSHED, at={"id": "{{hook}}"},
         save={"hook_secret": "body.webhook_secret"}),
    Step("POST " + WS + "/duties/{id}/webhook", "A delivery with a wrong signature is refused", 401, DELIVERY, who="nobody",
         at={"id": "{{hook}}"}, headers={"X-Hub-Signature-256": "sha256=" + "0" * 64}),
    Step("POST " + WS + "/duties/{id}/webhook", "A signed delivery is recorded", body=DELIVERY, who="nobody", at={"id": "{{hook}}"},
         headers={"X-Hub-Signature-256": "{{signature}}"}, checks="expect(body.duplicate).to.equal(false);",
         before=f"""const hmac = require("crypto-js").HmacSHA256({json.dumps(json.dumps(DELIVERY))}, bru.getVar("hook_secret"));
bru.setVar("signature", "sha256=" + hmac.toString());"""),
    # Previews need a domain of their own, which this Deployment does not have.
    Step("GET /api/previews/availability", "The dashboard asks for previews"),
    Step("POST /api/previews/file-tickets", "Without a preview domain no file gets a ticket", 409,
         {"workspace_id": "{{ws}}", "file_id": "{{file}}", "version": 1}, why="preview/tests.rs issues and redeems tickets"),
    Step("POST /api/previews/artifact-tickets", "Without a preview domain no Artifact gets a ticket", 409,
         {"workspace_id": "{{ws}}", "artifact_id": "{{artifact}}", "version": 1}, why="preview/tests.rs issues and redeems tickets"),
    Step("POST /api/previews/live-tickets", "An unknown preview gets no ticket", 403, {"live_preview_id": ABSENT},
         why="preview/tests.rs issues and redeems tickets"),
    Step("GET /api/executions/{run}/live-preview", "The owner looks for the Run's preview"),
    Step("POST /api/executions/{run}/live-preview/stop", "There is no preview to stop", 204, {}),
]
FAREWELL = [
    Step("DELETE " + TENANT + "/secrets/{name}", "The owner removes the secret", 204, {"expected_revision": 1}),
    Step("DELETE " + WS + "/memory/notes/{id}", "The owner removes the note", 204),
    Step("DELETE " + WS + "/files/{id}", "The owner removes the file", 204),
    Step("DELETE " + TENANT + "/members/{identity_id}", "The owner removes the Member", 204),
    Step("GET " + WS, "Whoever was removed finds nothing", 404, who="member"),
    Step("DELETE " + WS, "The owner deletes the closed room", 204, at={"ws": "{{aside}}"}),
    Step("GET " + WS, "A deleted Workspace is gone", 404, at={"ws": "{{aside}}"}),
    Step("DELETE " + TENANT, "The owner deletes the other Tenant", 204, at={"tenant": "{{spare_tenant}}"}),
    Step("GET " + TENANT, "A deleted Tenant is gone", 404, at={"tenant": "{{spare_tenant}}"}),
    Step("POST /auth/logout", "The browser signs out", 204, {}, who="browser"),
    Step("GET /api/session", "Its cookies are worth nothing now", 401, who="browser"),
    Step("GET /api/session", "The person's other browser is still signed in", who="nobody", headers={"Cookie": "{{first_cookie}}"}),
    Step("POST /auth/logout-all", "The person signs out everywhere", 204, {}),
    Step("GET /api/session", "The other browser is signed out too", 401, who="nobody", headers={"Cookie": "{{first_cookie}}"}),
]
# Whoever follows events keeps the answer open. test-bruno-api.py reads them as a client does.
STREAMS = {"GET " + WS + "/events/stream", "GET " + TASK + "/events/stream"}
# These decide from the body or a signature, and not from a session.
SELF_AUTHENTICATING = {"POST /auth/desktop/start", "GET /auth/desktop/authorize", "POST /auth/desktop/authorize",
                       "POST /auth/desktop/exchange", "POST /auth/desktop/refresh", "POST /auth/desktop/revoke",
                       "POST /auth/backchannel-logout", "GET /auth/config",
                       "GET /oauth/consent", "POST /oauth/consent", "GET /mcp", "POST /mcp", "DELETE /mcp"}
# A person of another Tenant is told that these do not exist. Everything else refuses them.
HIDDEN = {"GET " + TENANT, "GET " + TENANT + "/workspaces", "GET " + WS, "DELETE " + WS + "/members/{identity_id}",
          "GET /api/executions/{run}/live-preview", "POST /api/executions/{run}/live-preview/stop"}


def operations(document):
    return {f"{method.upper()} {path}": operation
            for path, methods in document["paths"].items() for method, operation in methods.items() if method in METHODS}


def refusals(name, operation, valid):
    """Who and what `name` must turn away. `valid` is a step that it accepts, or refuses for `valid.why` only."""
    if operation.get("security") == [] or name in SELF_AUTHENTICATING:
        return
    method, path = name.split(" ")
    same = dataclasses.replace(valid, status=401, save={}, checks="", why="", before="")
    yield dataclasses.replace(same, who="nobody", label="Nobody is let in without a credential")
    yield dataclasses.replace(same, who="forged", label="A forged credential is refused")
    if method in ("POST", "PUT", "PATCH", "DELETE"):
        for who in ("browser without CSRF token", "browser on another origin"):
            yield dataclasses.replace(same, who=who, label=f"A {who} is refused")
    if name in HIDDEN:
        yield dataclasses.replace(same, who="stranger", status=404, label="A person of another Tenant finds nothing")
    elif path.startswith((TENANT, WS)) and method != "OPTIONS":
        # The protocol of an upload is no secret of a Workspace.
        yield dataclasses.replace(same, who="stranger", status=403, label="A person of another Tenant is refused")
    if isinstance(valid.body, dict) and valid.body:
        yield dataclasses.replace(same, who=valid.who, status=valid.malformed, body="{", label="Malformed JSON is refused")


def contract(document, schema):
    """`schema` with each definition that it names, however deep."""
    found, waiting = {}, [schema]
    while waiting:
        value = waiting.pop()
        if isinstance(value, dict):
            if isinstance(name := value.get("$ref"), str) and (name := name.rsplit("/", 1)[1]) not in found:
                found[name] = document["components"]["schemas"][name]
                waiting.append(found[name])
            waiting.extend(value.values())
        elif isinstance(value, list):
            waiting.extend(value)
    return {"schema": schema, "definitions": found}


# Names the places that differ and never their values, so that evidence can quote it.
VALIDATOR = """const contract = %s;
const same = (left, right) => JSON.stringify(left) === JSON.stringify(right);
function wrong(value, schema, at) {
  if (schema === true) return [];
  if (schema === false) return [at + " must be absent"];
  if (schema.$ref) return wrong(value, contract.definitions[schema.$ref.split("/").pop()], at);
  const found = [];
  if ("const" in schema && !same(schema.const, value)) found.push(at + " is not its constant");
  if (schema.enum && !schema.enum.some(item => same(item, value))) found.push(at + " is no known value");
  const kind = value === null ? "null" : Array.isArray(value) ? "array" : typeof value;
  const types = [].concat(schema.type || []);
  if (types.length && !types.some(type => type === kind || (type === "integer" && Number.isInteger(value))))
    return found.concat(at + " is " + kind + " and not " + types.join(" or "));
  for (const part of schema.allOf || []) found.push(...wrong(value, part, at));
  for (const parts of [schema.anyOf, schema.oneOf])
    if (parts && !parts.some(part => wrong(value, part, at).length === 0)) found.push(at + " has none of its shapes");
  if (kind === "object") {
    for (const name of schema.required || []) if (!(name in value)) found.push(at + "." + name + " is missing");
    for (const [name, item] of Object.entries(value)) {
      const known = (schema.properties || {})[name];
      if (known !== undefined) found.push(...wrong(item, known, at + "." + name));
      else if (typeof schema.additionalProperties === "object") found.push(...wrong(item, schema.additionalProperties, at + "[]"));
    }
  }
  if (kind === "array" && schema.items) value.forEach(item => found.push(...wrong(item, schema.items, at + "[]")));
  return found;
}
expect([...new Set(wrong(body, contract.schema, "answer"))]).to.eql([]);"""


def tests(step, document, operation):
    """The checks of one answer, as (name, JavaScript)."""
    yield f"Exact HTTP {step.status}", f"expect(res.getStatus()).to.equal({step.status});"
    if operation is None:
        return
    documented = operation["responses"].get(str(step.status))
    if documented is None:
        raise ValueError(f"{step.operation} does not document {step.status}: {step.label}")
    media = documented.get("content", {})
    if step.status >= 400 and not step.operation.startswith("HEAD "):
        yield "A refusal gives its reason and no internals", (
            'expect(typeof body.error).to.equal("string"); expect(body.error.length).to.be.greaterThan(0);\n'
            r'expect(JSON.stringify(body)).to.not.match(/postgres:\/\/|SELECT .* FROM |aidash_(desktop|refresh|mcp|mcpr)_/);')
    elif not media and step.status < 300:
        yield "An empty answer is empty", 'expect(res.getBody() || "").to.equal("");'
    elif media:
        yield "Documented media type", (
            f'expect({json.dumps(sorted(media))}).to.include((res.getHeader("content-type") || "").split(";")[0]);'
            if "application/octet-stream" not in media else 'expect(res.getHeader("content-type")).to.be.a("string");')
        if schema := media.get("application/json", {}).get("schema"):
            yield "Documented fields and types", VALIDATOR % json.dumps(contract(document, schema), separators=(",", ":"))
    if step.save:
        yield "It has what later steps need", (
            f'for (const name of {json.dumps(list(step.save))}) expect(bru.getVar(name), name).to.be.a("string").that.is.not.empty;')
    if step.checks:
        yield step.label, step.checks


def address(step):
    if not step.operation:
        return "GET", step.at["url"]
    method, path = step.operation.split(" ")
    parts = path.split("/")
    for index, part in enumerate(parts):
        if part.startswith("{"):
            name = part.strip("{}")
            parts[index] = step.at.get(name) or PARAMETERS[parts[index - 1] if name == "id" else name]
    return method, "{{base_url}}" + "/".join(parts) + (f"?{step.query}" if step.query else "")


def block(name, lines):
    return name + " {\n" + "\n".join("  " + line for line in lines.splitlines()) + "\n}\n"


def request(number, step, document, operation):
    """One .bru file."""
    method, url = address(step)
    headers = {"Accept": "application/json", **WHO[step.who], **step.headers}
    kind, body = "none", ""
    if step.body is not None:
        headers["Content-Type"] = step.media
        if step.body == "{":
            # The client quotes a broken JSON text, but sends the bytes of a file as they are.
            kind, body = "file", block("body:file", "file1: @file(fixtures/malformed-json.txt) @contentType(application/json)")
        elif step.media == "application/x-www-form-urlencoded":
            kind = "formUrlEncoded"
            body = block("body:form-urlencoded", "\n".join(pair.replace("=", ": ", 1) for pair in step.body.split("&")))
        else:
            kind, body = "text", block("body:text", step.body if isinstance(step.body, str) else json.dumps(step.body))
    text = [
        block("meta", f"name: {number:04} {step.label}\ntype: http\nseq: {number}"),
        block(method.lower(), f"url: {url}\nbody: {kind}\nauth: none"),
        block("headers", "\n".join(f"{name}: {value}" for name, value in headers.items())), body,
    ]
    if step.before:
        text.append(block("script:pre-request", step.before))
    if step.save:
        saved = "\n".join(f"bru.setVar({json.dumps(name)}, {value});" for name, value in step.save.items())
        text.append(block("script:post-response", f"const body = res.getBody();\n{COOKIE_JAR}\n{saved}"))
    checks = list(tests(step, document, operation))
    text.append(block("tests", "\n".join(f"test({json.dumps(name)}, function () {{\nconst body = res.getBody();\n{code}\n}});"
                                         for name, code in checks)))
    return "\n".join(part for part in text if part), [name for name, _ in checks]


def scenarios(document):
    """Every step in its order: the journeys, what each operation refuses, and the end of the journeys."""
    known = operations(document)
    steps = [*STEPS, *FAREWELL]
    named = {step.operation for step in steps if step.operation} | STREAMS
    if unknown := sorted(named - set(known)):
        raise ValueError(f"the API has no such operations: {unknown}")
    if missing := sorted(set(known) - named):
        raise ValueError(f"operations without a journey step: {missing}")
    accepted = {}
    for step in steps:
        if step.operation and (step.status < 400 or step.why):
            accepted.setdefault(step.operation, step)
    for name in STREAMS:
        accepted[name] = Step(name, "")
    if unproven := sorted(set(known) - set(accepted)):
        raise ValueError(f"operations that no step completes, and no step says who checks them: {unproven}")
    generated = [refusal for name, operation in known.items() for refusal in refusals(name, operation, accepted[name])]
    return [(step, known.get(step.operation)) for step in (*STEPS, *generated, *FAREWELL)]


def render(document):
    """Write the collection's requests and return what a complete report has to contain."""
    directory = COLLECTION / "contracts"
    shutil.rmtree(directory, ignore_errors=True)
    directory.mkdir()
    written = []
    for number, (step, operation) in enumerate(scenarios(document), 1):
        text, checks = request(number, step, document, operation)
        (directory / f"{number:04}.bru").write_text(text)
        written.append({"name": f"{number:04} {step.label}", "operation": step.operation, "status": step.status, "checks": checks})
    return written


def api_document(binary):
    exported = subprocess.run([str(binary), "openapi"], stdout=subprocess.PIPE, check=True, timeout=60)
    return json.loads(exported.stdout)


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--binary", type=pathlib.Path, required=True, help="the aidash or manage program")
    document = api_document(parser.parse_args().binary.resolve(strict=True))
    written = render(document)
    print(f"Bruno contracts: {len(operations(document))} operations, {len(written)} requests")


if __name__ == "__main__":
    main()
