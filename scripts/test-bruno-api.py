#!/usr/bin/env python3
"""Run Bruno against a real Aidash process and a disposable PostgreSQL database.

Only the external OIDC provider is a protocol fixture. Aidash routes, dependency
composition, authorization, cookies, CSRF, persistence and migrations are real.
"""

import argparse
from collections import Counter
from bruno_contracts import load_manifest, inventory, render
from administrator_fixture import administrator_identity, issue_administrator
from workload_fixture import issuer_environment
from oidc_fixture import IdentityProvider, checked, oidc_environment
import contextlib
import hashlib
import http.server
import json
import os
import pathlib
import re
import secrets
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import threading
import time
import urllib.parse
import urllib.request
import uuid

ROOT = pathlib.Path(__file__).resolve().parents[1]
COLLECTION = ROOT / "server/tests/bruno"


def bruno_base_settings():
    """Run the missing-Store scenarios with the Self-hosted example's other settings."""
    example = (ROOT / "server/settings/base.example.toml").read_text()
    sections = re.split(r"(?m)(?=^\[)", example)
    return "".join(
        section for section in sections
        if not section.startswith(("[provider_credentials]", "[provider_credentials."))
    )


def inventory_difference(required, observed):
    """Only registered method/path multiplicities enter failure diagnostics."""
    def entries(counter):
        return [
            {"method": method, "path": path, "count": count}
            for (method, path), count in sorted(counter.items())
        ]

    return {
        "missing_from_native": entries(required - observed),
        "extra_in_native": entries(observed - required),
    }


@contextlib.contextmanager
def database(args, name):
    """Create/drop only this invocation's unique fixture database."""
    if not re.fullmatch(r"aidash_bruno_[0-9a-f]{16}", name):
        raise ValueError("invalid fixture database name")
    prefix = (
        ["docker", "exec", "-i", args.postgres_container]
        if args.postgres_container
        else ["docker", "compose", "exec", "-T", "postgres"]
    )
    command = [
        *prefix,
        "psql",
        "-U",
        args.postgres_user,
        "-d",
        "postgres",
        "-v",
        "ON_ERROR_STOP=1",
    ]
    # Avoid inheriting extensions or application objects from a developer's
    # customized template1 database. As in a deployment (#262), the owner role
    # owns the database, the superuser creates the superuser-only extensions,
    # and the server role receives DML on the tables the owner creates.
    checked(
        command,
        input=f'CREATE DATABASE "{name}" OWNER aidash_owner TEMPLATE template0;'.encode(),
        cwd=ROOT,
    )
    # Drop the database even when the setup below fails part-way.
    try:
        in_database = [*command[:-4], "-d", name, "-v", "ON_ERROR_STOP=1"]
        checked(
            in_database,
            input=(
                "CREATE EXTENSION pg_jsonschema WITH SCHEMA public; CREATE EXTENSION vector; "
                "ALTER DEFAULT PRIVILEGES FOR ROLE aidash_owner "
                "GRANT SELECT, INSERT, UPDATE, DELETE ON TABLES TO aidash_server; "
                "ALTER DEFAULT PRIVILEGES FOR ROLE aidash_owner "
                "GRANT USAGE, SELECT ON SEQUENCES TO aidash_dml;"
            ).encode(),
            cwd=ROOT,
        )
        # PGroonga's crash-safe worker starts asynchronously; retry only its
        # preparing state, each time on a fresh backend.
        deadline = time.monotonic() + 30
        for statement in (
            "CREATE EXTENSION IF NOT EXISTS pgroonga;",
            "SELECT pgroonga_command('io_flush');",
        ):
            while True:
                try:
                    checked(in_database, input=statement.encode(), cwd=ROOT)
                    break
                except subprocess.CalledProcessError as error:
                    if (
                        b"pgroonga_crash_safer is preparing" not in error.stderr
                        or time.monotonic() >= deadline
                    ):
                        raise
                    time.sleep(0.1)
        yield
    finally:
        checked(
            command, input=f'DROP DATABASE "{name}" WITH (FORCE);'.encode(), cwd=ROOT
        )


def login_url(role, database, args):
    """The fixture database URL for one of the roles Compose's init script creates."""
    return f"postgres://aidash_{role}@127.0.0.1:{args.postgres_port}/{database}?sslmode=verify-full"


def migrate(binary, environment, log):
    """Apply the native history as the owner; servers cannot change the schema."""
    with log.open("wb") as output:
        subprocess.run(
            [str(binary), "migrate"],
            cwd=ROOT,
            env=environment,
            stdout=output,
            stderr=output,
            check=True,
            timeout=600,
        )


@contextlib.contextmanager
def node(binary, environment, log):
    with log.open("wb") as output:
        child = subprocess.Popen(
            [str(binary), "server"],
            cwd=ROOT,
            env=environment,
            stdout=output,
            stderr=output,
        )
        try:
            yield child
        finally:
            if child.poll() is None:
                child.send_signal(signal.SIGTERM)
                try:
                    child.wait(timeout=30)
                except subprocess.TimeoutExpired:
                    child.kill()
                    child.wait(timeout=10)


def create_tenant(base, deployment_administrator, label):
    """Create the journey's Tenant; Aidash assigns its name (ADR 0050)."""
    request = urllib.request.Request(
        base + "/api/tenants",
        data=json.dumps({"label": label}).encode(),
        headers={
            "Authorization": "Bearer " + deployment_administrator,
            "Content-Type": "application/json",
        },
        method="POST",
    )
    with urllib.request.urlopen(request, timeout=10) as response:
        if response.status != 201:
            raise RuntimeError("the Tenant creation API did not create a Tenant")
        return json.load(response)["name"]


def administer_policy(base, deployment_administrator, tenant, revision, bundle):
    """Replace the Tenant's policy as the Deployment Administrator.

    The policy snapshot and whole-policy replacement are administered routes
    (ADR 0026); the administrator holds no other Tenant authority (#484).
    """
    request = urllib.request.Request(
        base + f"/api/authorization/{tenant}",
        data=json.dumps({"expected_revision": revision, "bundle": bundle}).encode(),
        headers={
            "Authorization": "Bearer " + deployment_administrator,
            "Content-Type": "application/json",
        },
        method="POST",
    )
    with urllib.request.urlopen(request, timeout=10) as response:
        if response.status != 200:
            raise RuntimeError("the policy replacement API did not accept the policy")


def issue_subject_credential(manage, environment, tenant, subject):
    """Mint a Subject Credential from the host, never over HTTP (#484).

    A Deployment Administrator cannot issue a Tenant's credentials, so the
    harness uses Host Access: the command opens the database with the server's
    own settings and prints the credential once as JSON.
    """
    output = checked(
        [
            str(manage),
            "issue-subject-credential",
            "--tenant",
            tenant,
            "--subject",
            subject,
            "--label",
            "bruno_host",
            "--expires-in-seconds",
            "3600",
        ],
        cwd=ROOT / "server",
        env=environment,
        text=True,
    ).stdout
    issued = json.loads(output.strip().splitlines()[-1])
    return issued["token"], issued["credential"]["id"]


def default_node(base, subject_token, tenant):
    """Use the Tenant's assigned Node for writes that check its existence.

    Listing Nodes needs `node.read`, which only a Tenant subject can hold.
    """
    request = urllib.request.Request(
        base + f"/api/tenants/{tenant}/nodes",
        headers={"Authorization": "Bearer " + subject_token},
    )
    with urllib.request.urlopen(request, timeout=10) as response:
        nodes = [node for node in json.load(response) if node["default"]]
    if len(nodes) != 1:
        raise RuntimeError("the fixture Tenant must have exactly one default Node")
    return nodes[0]["name"]


def wait_for_health(child, base, log, environment):
    deadline = time.monotonic() + 120
    while time.monotonic() < deadline:
        if child.poll() is not None:
            detail = log.read_text(errors="replace")[-3000:]
            for key, value in environment.items():
                if (
                    "SECRET" in key or "TOKEN" in key or key == "DATABASE_URL"
                ) and value:
                    detail = detail.replace(value, "<redacted>")
            detail = re.sub(
                r"(?:https?|postgres(?:ql)?|nats)://[^\s\"']+", "<url>", detail
            )
            raise RuntimeError(
                f"Aidash exited during startup with code {child.returncode}: {detail}"
            )
        try:
            with urllib.request.urlopen(base + "/health", timeout=2) as response:
                if response.status == 200:
                    return
        except OSError:
            pass
        time.sleep(0.2)
    raise RuntimeError("Aidash startup did not become healthy")


class StreamController:
    """Terminate only the three owned real SSE processes after response headers."""

    def __init__(self, factories):
        self.factories = factories
        self.children = {}
        self.timers = []
        controller = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_POST(self):
                match = re.fullmatch(r"/drain/([123])", self.path)
                if not match:
                    self.send_error(404)
                    return
                number = int(match[1]) - 1
                if number in controller.children:
                    self.send_error(409)
                    return
                # End each real process before starting the next one; ordinary
                # PostgreSQL limits need not accommodate three idle SSE replicas.
                for previous in controller.children.values():
                    previous.wait(timeout=30)
                child = controller.factories[number]()
                controller.children[number] = child

                def drain():
                    if child.poll() is None:
                        child.send_signal(signal.SIGTERM)

                timer = threading.Timer(2, drain)
                controller.timers.append(timer)
                timer.start()
                self.send_response(204)
                self.send_header("Content-Length", "0")
                self.end_headers()

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.server.daemon_threads = True
        self.origin = f"http://127.0.0.1:{self.server.server_port}"
        self.thread = threading.Thread(
            target=self.server.serve_forever, kwargs={"poll_interval": 0.1}, daemon=True
        )

    def __enter__(self):
        try:
            self.thread.start()
        except BaseException:
            self.server.server_close()
            raise
        return self

    def __exit__(self, *_):
        self.server.shutdown()
        self.server.server_close()
        self.thread.join(timeout=5)
        for timer in self.timers:
            timer.cancel()
            timer.join(timeout=5)


def summarize(report, expected, scenarios):
    """Publish only names and pass/fail evidence; never headers, URLs or bodies."""
    iterations = json.loads(report.read_text())
    required_checks = {
        scenario["name"]: Counter(scenario.get("required_checks", []))
        for scenario in scenarios
    }
    requests = []
    for iteration in iterations:
        for result in iteration.get("results", []):
            checks = []
            for key in [
                "testResults",
                "assertionResults",
                "preRequestTestResults",
                "postResponseTestResults",
            ]:
                for check in result.get(key) or []:
                    checks.append(
                        {
                            "name": check.get("description", check.get("name", key)),
                            "status": check.get("status"),
                        }
                    )
            passed = (
                not result.get("error")
                and not result.get("skipped")
                and bool(checks)
                and all(check["status"] == "pass" for check in checks)
                and (
                    not required_checks.get(result["name"])
                    or Counter(check["name"] for check in checks)
                    == required_checks[result["name"]]
                )
            )
            requests.append(
                {
                    "name": result["name"],
                    "status": result.get("response", {}).get("status"),
                    "passed": passed,
                    "checks": checks,
                }
            )
            if (
                result.get("error")
                or result.get("response", {}).get("status") == "error"
            ):
                # Classify failures without retaining values from URLs, headers,
                # exception messages or request bodies in published evidence.
                message = str(result.get("error", "")).lower()
                requests[-1]["error_categories"] = [
                    category
                    for category in (
                        "parse error",
                        "unexpected content-length",
                        "invalid header",
                        "socket hang up",
                        "connection refused",
                        "timeout",
                        "not a function",
                        "not defined",
                        "undefined",
                        "properties",
                        "json",
                        "redirect",
                        "fixture snapshot unavailable",
                    )
                    if category in message
                ]
    actual = [request["name"] for request in requests]
    complete = Counter(actual) == Counter(expected)
    by_name = {request["name"]: request for request in requests}
    coverage = {}
    for scenario in scenarios:
        if scenario["endpoint"]:
            item = coverage.setdefault(
                scenario["endpoint"], {"expected": 0, "executed": 0, "passed": 0}
            )
            item["expected"] += 1
            observed = by_name.get(scenario["name"])
            item["executed"] += observed is not None
            item["passed"] += bool(observed and observed["passed"])
    complete = (
        complete
        and len(coverage) == len({scenario["endpoint"] for scenario in scenarios if scenario.get("endpoint")})
        and all(
            3 <= item["expected"] <= 10 and item["expected"] == item["executed"]
            for item in coverage.values()
        )
    )
    return {
        "complete": complete,
        "endpoints": coverage,
        "endpoint_count": len(coverage),
        "passed": complete and all(request["passed"] for request in requests),
        "expected_requests": len(expected),
        "executed_requests": len(requests),
        "passed_requests": sum(request["passed"] for request in requests),
        "requests": requests,
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=pathlib.Path, required=True)
    parser.add_argument("--cli", default="bru")
    parser.add_argument(
        "--manage",
        type=pathlib.Path,
        help="Native management executable; defaults to the sibling manage binary",
    )
    parser.add_argument(
        "--postgres-container",
        help="Existing fixture container; otherwise use the project's Compose postgres service",
    )
    parser.add_argument(
        "--postgres-port",
        type=int,
        default=int(os.environ.get("AIDASH_POSTGRES_PORT", "54370")),
    )
    parser.add_argument("--postgres-user", default="aidash")
    parser.add_argument(
        "--nats-url",
        default=os.environ.get(
            "NATS_URL",
            f"tls://127.0.0.1:{os.environ.get('AIDASH_NATS_PORT', '42270')}",
        ),
    )
    parser.add_argument(
        "--evidence-dir", type=pathlib.Path, default=ROOT / "private/bruno"
    )
    args = parser.parse_args()
    # Servers no longer log in as the bootstrap user (#262); a password set only
    # for that user would otherwise be ignored and fail later as an auth error.
    fixture_root = pathlib.Path(os.environ["AIDASH_TEST_PKI"]).resolve(strict=True)
    binary = args.binary.resolve(strict=True)
    cli = shutil.which(args.cli)
    if cli is None:
        raise SystemExit("Bruno CLI is required; install @usebruno/cli@3.1.3")
    if not 1 <= args.postgres_port <= 65535:
        raise SystemExit("invalid PostgreSQL port")
    checked(["docker", "ps"], cwd=ROOT)
    run_id = uuid.uuid4().hex[:16]
    database_name = "aidash_bruno_" + run_id
    node_id = "aidash://bruno-" + run_id
    evidence = args.evidence_dir.resolve() / run_id
    evidence.mkdir(parents=True, mode=0o700)
    # Record the executable and actual source state independently of test outcomes.
    revision = subprocess.check_output(
        ["git", "rev-parse", "HEAD"], cwd=ROOT, text=True
    ).strip()
    dirty = bool(subprocess.check_output(["git", "status", "--porcelain"], cwd=ROOT))
    source = {
        "head": revision,
        "dirty": dirty,
        "binary_sha256": hashlib.sha256(binary.read_bytes()).hexdigest(),
        "cli_version": checked([cli, "--version"], text=True).stdout.strip(),
    }
    # The request files and scenarios.json are not committed. Render them here so a
    # direct run with a prebuilt binary works on a fresh checkout too.
    render()
    routes, scenarios = load_manifest()
    expected = [scenario["name"] for scenario in scenarios]
    manage = (args.manage or binary.with_name("manage")).resolve(strict=True)
    (evidence / "source.json").write_text(json.dumps(source, indent=2) + "\n")
    with tempfile.TemporaryDirectory(
        prefix="aidash-bruno-", dir="/tmp"
    ) as private_path:
        private = pathlib.Path(private_path)
        with contextlib.ExitStack() as resources:
            resources.enter_context(database(args, database_name))
            provider = resources.enter_context(IdentityProvider(private))
            with socket.socket() as listener:
                listener.bind(("127.0.0.1", 0))
                port = listener.getsockname()[1]
            base = f"http://127.0.0.1:{port}"
            browser_origin = f"https://127.0.0.1:{port}"
            settings = private / "settings"
            settings.mkdir()
            (settings / "base.toml").write_text(bruno_base_settings())
            (settings / "local.toml").write_text(
                '[core]\nallowed_hosts = ["127.0.0.1", "localhost"]\n'
            )
            web = private / "web"
            web.mkdir()
            (web / "index.html").write_text(
                "<!doctype html><title>Bruno frontend fixture</title><main>Bruno frontend fixture</main>\n"
            )
            (web / "assets").mkdir()
            (web / "assets/probe.txt").write_text("bruno-asset\n")
            environment = {
                key: value
                for key, value in os.environ.items()
                if not key.startswith(("AIDASH_", "REINHARDT_"))
            }
            environment.update(
                {
                    "REINHARDT_ENV": "local",
                    "REINHARDT_SETTINGS_DIR": str(settings),
                    "DATABASE_URL": login_url("server", database_name, args),
                    "NATS_URL": args.nats_url,
                    **issuer_environment(fixture_root, private / "server-material"),
                    "AIDASH_DEPLOYMENT_ID": node_id,
                    "AIDASH_ENDPOINT": base,
                    "AIDASH_LISTEN": f"127.0.0.1:{port}",
                    "REINHARDT_SECRET_KEY": secrets.token_hex(32),
                    "AIDASH_API_RATE_BURST": "10000",
                    "AIDASH_WEB_DIR": str(web),
                    **oidc_environment(provider, browser_origin),
                }
            )
            environment["NO_PROXY"] = environment["no_proxy"] = "127.0.0.1,localhost"
            migrate(
                binary,
                dict(environment, **issuer_environment(fixture_root, private / "migration-material"),
                     DATABASE_URL=login_url("owner", database_name, args)),
                private / "migrate.log",
            )
            child = resources.enter_context(
                node(binary, environment, private / "server.log")
            )
            wait_for_health(child, base, private / "server.log", environment)
            urls = checked(
                [str(manage), "showurls"],
                cwd=ROOT / "server",
                env=environment,
                text=True,
            )
            observed = inventory(urls.stdout + urls.stderr)
            required = Counter((route["method"], route["path"]) for route in routes)
            # Save native evidence even when paths match: an unchanged identity
            # can still have a stale request/response contract.
            lines = [line for line in (urls.stdout + urls.stderr).splitlines() if inventory(line)]
            native_urls = evidence / "showurls.txt"
            native_urls.write_text("\n".join(lines) + "\n")
            schema = checked([str(manage), "openapi"], cwd=ROOT / "server", env=environment)
            native_schema = evidence / "openapi.json"
            native_schema.write_text(json.dumps(json.loads(schema.stdout)) + "\n")
            if observed != required:
                raise RuntimeError(
                    "native showurls inventory differs from the Bruno catalog"
                    + ": " + json.dumps(inventory_difference(required, observed), sort_keys=True)
                )
            # Do not execute requests against a catalog with stale or missing
            # schema authority merely because its route inventory matches.
            catalog = COLLECTION / "contracts.json"
            checked(
                [sys.executable, str(ROOT / "scripts/export-bruno-catalog.py"),
                 "--showurls", str(native_urls), "--openapi", str(native_schema),
                 "--metadata", str(catalog), "--check", str(catalog)],
                cwd=ROOT,
                env=environment,
            )
            stream_factories = []
            stream_bases = []
            for number in range(1, 4):
                with socket.socket() as listener:
                    listener.bind(("127.0.0.1", 0))
                    stream_port = listener.getsockname()[1]
                stream_base = f"http://127.0.0.1:{stream_port}"
                stream_env = {
                    **environment,
                    "AIDASH_LISTEN": f"127.0.0.1:{stream_port}",
                    **issuer_environment(fixture_root, private / f"stream-{number}-material"),
                    "AIDASH_ENDPOINT": stream_base,
                }

                def start_stream(
                    number=number, stream_env=stream_env, stream_base=stream_base
                ):
                    log = private / f"stream-{number}.log"
                    stream_child = resources.enter_context(
                        node(binary, stream_env, log)
                    )
                    wait_for_health(stream_child, stream_base, log, stream_env)
                    return stream_child

                stream_factories.append(start_stream)
                stream_bases.append(stream_base)
            control = resources.enter_context(StreamController(stream_factories))
            prefix = (["docker", "exec", "-i", args.postgres_container] if args.postgres_container
                      else ["docker", "compose", "exec", "-T", "postgres"])
            identity = administrator_identity(
                lambda sql: checked([*prefix, "psql", "-U", args.postgres_user, "-d",
                                     database_name, "-v", "ON_ERROR_STOP=1", "-c", sql], cwd=ROOT),
                environment["AIDASH_OIDC_ISSUER"],
            )
            deployment_administrator = issue_administrator(manage, identity, environment, ROOT)
            tenant = create_tenant(base, deployment_administrator, "bruno-" + run_id)
            # The Deployment Administrator writes a bootstrap policy (revision 1
            # to 2) that lets alice read the Tenant's Nodes and revoke
            # credentials; journey 05 replaces it with the scoped policy.
            administer_policy(
                base,
                deployment_administrator,
                tenant,
                1,
                {
                    "tenant": tenant,
                    "subjects": {"alice": {"kind": "user"}, "bob": {"kind": "user"}},
                    "policies": [
                        {
                            "id": "bootstrap-node-read",
                            "effect": "allow",
                            "subjects": {"ids": ["alice"]},
                            "actions": ["node.read"],
                            "resources": {"kinds": ["node"]},
                        }
                    ],
                },
            )
            alice_token, alice_credential = issue_subject_credential(
                manage, environment, tenant, "alice"
            )
            bob_token, bob_credential = issue_subject_credential(
                manage, environment, tenant, "bob"
            )
            contract_token, _ = issue_subject_credential(
                manage, environment, tenant, "alice"
            )
            variables = {
                "base_url": base,
                "browser_origin": browser_origin,
                "node_id": node_id,
                "tenant": tenant,
                "tenant_node": default_node(base, alice_token, tenant),
                "issuer": provider.issuer,
                "deployment_administrator_token": deployment_administrator,
                "alice_token": alice_token,
                "alice_credential_id": alice_credential,
                "bob_token": bob_token,
                "bob_credential_id": bob_credential,
                "contract_alice_token": contract_token,
                "control_url": control.origin,
                **{
                    f"stream_base_{number}": value
                    for number, value in enumerate(stream_bases, 1)
                },
            }
            env_file = private / "environment.json"
            env_file.write_text(
                json.dumps(
                    {
                        "name": "Disposable local fixture",
                        "variables": [
                            {
                                "name": key,
                                "value": value,
                                "enabled": True,
                                "secret": key.endswith("_token"),
                            }
                            for key, value in variables.items()
                        ],
                    }
                )
            )
            env_file.chmod(0o600)
            report = private / "raw-report.json"
            with (private / "bruno.log").open("wb") as output:
                completed = subprocess.run(
                    [
                        cli,
                        "run",
                        "-r",
                        "--env-file",
                        str(env_file),
                        "--disable-cookies",
                        "--sandbox",
                        "safe",
                        "--reporter-skip-all-headers",
                        "--reporter-json",
                        str(report),
                    ],
                    cwd=COLLECTION,
                    env={
                        **os.environ,
                        "NO_PROXY": "127.0.0.1,localhost",
                        "no_proxy": "127.0.0.1,localhost",
                    },
                    stdout=output,
                    stderr=output,
                    timeout=1800,
                )
            result = (
                summarize(report, expected, scenarios)
                if report.exists()
                else {
                    "complete": False,
                    "passed": False,
                    "expected_requests": len(expected),
                    "executed_requests": 0,
                    "passed_requests": 0,
                    "requests": [],
                }
            )
            result.update(
                {
                    "source": source,
                    "provider_calls": provider.calls.copy(),
                    "cli_exit_code": completed.returncode,
                    "server_exit_code": child.poll(),
                }
            )
            # Panic locations are useful failure evidence; surrounding log lines
            # may contain identity or database values and remain private.
            log = (private / "server.log").read_text(errors="replace")
            result["server_panic_locations"] = re.findall(
                r"panicked at ([^\s:]+:\d+:\d+)", log
            )
            result["passed"] = (
                result["passed"]
                and completed.returncode == 0
                and all(provider.calls[name] > 0 for name in provider.calls)
            )
            (evidence / "report.json").write_text(json.dumps(result, indent=2) + "\n")
            # Private raw reports contain credentials and are removed by the directory guard.
            print(
                f"Bruno real API: {result['passed_requests']}/{result['expected_requests']} requests passed; complete={result['complete']}; evidence={evidence}"
            )
            if not result["passed"]:
                failed = [
                    request["name"]
                    for request in result["requests"]
                    if not request["passed"]
                ]
                print("Failed request names: " + ", ".join(failed))
                raise SystemExit(1)


if __name__ == "__main__":
    main()
