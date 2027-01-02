"""One disposable Aidash for acceptance: PostgreSQL, the real server, Workers and a scripted model.

Everything runs as a Deployment runs it: `setup-roles` and `migrate` prepare the database, the
server and the Workers sign in with their own roles, and people sign in through an OIDC issuer.
Two things are test doubles: the issuer (`oidc_fixture`) and the language model (`ScriptedModel`).

Only the container and the processes that a `Stack` starts are removed at its end. Logs stay in
`private/acceptance/`.
"""

import http.server
import json
import os
import pathlib
import secrets
import signal
import socket
import subprocess
import tempfile
import threading
import time
import urllib.error
import urllib.request
import uuid

from oidc_fixture import BrowserSession, IdentityProvider, oidc_environment

ROOT = pathlib.Path(__file__).resolve().parents[1]
EVIDENCE = ROOT / "private" / "acceptance"
# Built by scripts/build-test-postgres.sh.
POSTGRES_IMAGE = "aidash-orm-test-postgres:17-pgvector-0.8.7"
DATABASE = "aidash_workspace"
SUPERUSER, OWNER, SERVER, WORKER = "aidash", "aidash_owner", "aidash_server", "aidash_worker"


def wait_for(probe, timeout=120, label="condition", every=0.2):
    """The first true answer of `probe`. A refused connection counts as no answer yet."""
    deadline = time.monotonic() + timeout
    last = None
    while time.monotonic() < deadline:
        try:
            value = probe()
            if value:
                return value
        except (OSError, urllib.error.URLError) as error:
            last = error
        time.sleep(every)
    raise AssertionError(f"Timed out after {timeout} s waiting for {label}: {last}")


def answers(url):
    with urllib.request.urlopen(url, timeout=5) as response:
        return response.status == 200


def free_port():
    with socket.socket() as probe:
        probe.bind(("127.0.0.1", 0))
        return probe.getsockname()[1]


def text(content):
    """The words of one chat message, whichever of its two shapes it has."""
    if isinstance(content, str):
        return content
    return "\n".join(part.get("text", "") for part in content or [])


def tool_call(identifier, name, arguments):
    return {"role": "assistant", "content": None, "tool_calls": [
        {"id": identifier, "type": "function", "function": {"name": name, "arguments": json.dumps(arguments)}}]}


def say(content):
    return {"role": "assistant", "content": content if isinstance(content, str) else json.dumps(content)}


def tool_results(messages):
    """What each tool call of this Run answered, by the identifier that the script gave the call.

    The scripts make only calls that Aidash has to accept, so a refused one ends the test.
    """
    found = {}
    for message in messages:
        if message["role"] == "tool":
            answer = json.loads(text(message["content"]))["content"]
            assert answer["status"] == "done", f"{message['tool_call_id']} was answered with {answer}"
            found[message["tool_call_id"]] = answer["data"]
    return found


def only(rows, label):
    assert len(rows) == 1, f"expected one {label}, found {json.dumps(rows, ensure_ascii=False)}"
    return rows[0]


class ScriptedModel:
    """An OpenAI-compatible model that answers from `reply(body)`, on a loopback port unless `address` names another.

    It is a protocol fixture, not a test of model quality. `requests` keeps every body in order.
    """

    def __init__(self, address=("127.0.0.1", 0)):
        self.lock = threading.Lock()
        self.requests = []
        self.errors = []
        self.server = http.server.ThreadingHTTPServer(address, self._handler())
        self.server.daemon_threads = True
        self.origin = f"http://127.0.0.1:{self.server.server_port}"

    def reply(self, body):
        raise NotImplementedError

    def __enter__(self):
        threading.Thread(target=self.server.serve_forever, kwargs={"poll_interval": 0.1}, daemon=True).start()
        return self

    def __exit__(self, *_):
        self.server.shutdown()
        self.server.server_close()

    def check(self):
        """Raise what went wrong while answering, which the Worker sees only as a failed call."""
        if self.errors:
            raise self.errors[0]

    def _handler(self):
        model = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def log_message(self, *_):
                pass

            def do_POST(self):
                body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                with model.lock:
                    model.requests.append(body)
                    served = len(model.requests)
                try:
                    message = model.reply(body)
                except Exception as error:  # noqa: BLE001 - `check` raises it in the test's own thread
                    model.errors.append(error)
                    self.send_error(500)
                    return
                raw = json.dumps({
                    "id": f"fixture-{served}", "object": "chat.completion", "model": body["model"],
                    "choices": [{"index": 0, "message": message,
                                 "finish_reason": "tool_calls" if message.get("tool_calls") else "stop"}],
                    "usage": {"prompt_tokens": 1200, "completion_tokens": 80, "total_tokens": 1280},
                }).encode()
                try:
                    self.send_response(200)
                    self.send_header("Content-Type", "application/json")
                    self.send_header("Content-Length", str(len(raw)))
                    self.end_headers()
                    self.wfile.write(raw)
                except (BrokenPipeError, ConnectionResetError):
                    pass  # The Worker that asked has been killed.

        return Handler


def task_input(messages):
    """The Goal, and for a judge the submission, as Aidash encloses them in the first message."""
    for message in messages:
        if message["role"] == "user":
            envelope = json.loads(text(message["content"]).split("\n")[0])
            if envelope["source"] == "task":
                return envelope["content"]
    raise AssertionError("the request names no Task")


class PeerModel(ScriptedModel):
    """Answers each request as the Run that makes it: `participant`, `judge` or `dreaming`."""

    ROLES = {"Work as an equal peer": "participant", "Investigate the entire Goal": "judge",
             "Extract reusable facts": "dreaming"}

    def reply(self, body):
        system, *messages = body["messages"]
        role = next((role for words, role in self.ROLES.items() if words in text(system["content"])), None)
        assert role, f"instructions of an unknown role: {system}"
        return getattr(self, role)(messages)

    def participant(self, messages):
        raise NotImplementedError

    def judge(self, messages):
        raise AssertionError("nothing was submitted to a judge")

    def dreaming(self, _):
        return say({"facts": [{"title": "Fixture", "text": "This Task ran in an acceptance test.",
                               "kind": "world", "learning": "fact", "source": 0}]})


class Person:
    """Someone signed in to the dashboard, with the Tenant and Workspace of their first sign-in."""

    def __init__(self, session):
        self.session = session
        self.api = session.api
        who = session.api("/api/session")
        self.tenant, self.workspace = who["default_tenant_id"], who["default_workspace_id"]


def scripted_agent(sql, person, origin, name, instructions):
    """An Agent of the person's Tenant that runs on the scripted model at `origin`.

    People can add only Models of a provider they connected, so a Keyless one enters by `sql`.
    """
    identifier = str(uuid.uuid4())
    definition = json.dumps({
        "provider": "openai_compatible", "model_id": "scripted", "endpoint": f"{origin}/v1", "streaming": False,
        "context_window": 128000, "provider_max_output_tokens": 16384, "modalities": ["text"], "media_routes": [],
        "reasoning_effort": None, "cost": {"estimate_nanocredits": 20_000_000},
    })
    sql("INSERT INTO tenant_models (id, tenant_id, name, connection_id, definition, enabled, created_by, created_at) "
        f"VALUES ('{identifier}', '{person.tenant}', 'Scripted {name}', NULL, '{definition}', true, NULL, now());")
    return person.api(f"/api/tenants/{person.tenant}/agents", {
        "name": name, "description": "Follows the script of an acceptance test.", "instructions": instructions,
        "engine": {"kind": "internal_model", "model_id": identifier},
        "skill_ids": [], "plugin_ids": [], "removed_default_tools": [],
    })


class Stack:
    """The database, the server and, with `dashboard`, the built dashboard in front of it."""

    def __init__(self, binary, name, dashboard=False):
        self.binary = pathlib.Path(binary).resolve()
        self.manage = self.binary.parent / "manage"
        for program in (self.binary, self.manage):
            if not program.exists():
                raise FileNotFoundError(f"Aidash program not found: {program}")
        self.name = f"{name}-{uuid.uuid4().hex[:8]}"
        self.dashboard = dashboard
        self.children = []
        self.files = []
        self.container = None

    def __enter__(self):
        self.temporary = tempfile.TemporaryDirectory(prefix="aidash-acceptance-", ignore_cleanup_errors=True)
        self.state = pathlib.Path(self.temporary.name)
        EVIDENCE.mkdir(parents=True, exist_ok=True)
        try:
            self._start_database()
            self.issuer = IdentityProvider(self.state)
            self.issuer.__enter__()
            self._start_server()
        except BaseException:
            self.__exit__()
            raise
        return self

    def __exit__(self, *_):
        for child in self.children:
            if child.poll() is None:
                child.send_signal(signal.SIGTERM)
        for child in self.children:
            try:
                child.wait(timeout=15)
            except subprocess.TimeoutExpired:
                child.kill()
                child.wait(timeout=10)
        for file in self.files:
            file.close()
        if hasattr(self, "issuer"):
            self.issuer.__exit__()
        if self.container:
            subprocess.run(["docker", "rm", "--force", "--volumes", self.container], stdout=subprocess.DEVNULL, check=False)
        self.temporary.cleanup()

    def _url(self, role):
        return f"postgres://{role}@127.0.0.1:{self.database_port}/{DATABASE}"

    def _start_database(self):
        self.container = f"aidash-{self.name}"
        subprocess.run(
            ["docker", "run", "--detach", "--name", self.container, "--publish", "127.0.0.1::5432",
             "--tmpfs", "/var/lib/postgresql/data", "--env", f"POSTGRES_USER={SUPERUSER}",
             "--env", f"POSTGRES_DB={DATABASE}", "--env", "POSTGRES_HOST_AUTH_METHOD=trust", POSTGRES_IMAGE,
             "postgres", "-c", "max_connections=400", "-c", "max_worker_processes=96", "-c", "fsync=off",
             "-c", "synchronous_commit=off", "-c", "full_page_writes=off"],
            stdout=subprocess.DEVNULL, check=True)
        published = subprocess.run(["docker", "port", self.container, "5432/tcp"],
                                   capture_output=True, text=True, check=True).stdout
        self.database_port = int(published.split()[0].rsplit(":", 1)[1])

        def ready():
            # The image first runs a server without TCP, so ask over TCP.
            return subprocess.run(["docker", "exec", self.container, "psql", "-h", "127.0.0.1", "-U", SUPERUSER,
                                   "-d", DATABASE, "-c", "SELECT 1"], capture_output=True, check=False).returncode == 0
        wait_for(ready, label="PostgreSQL")
        self.run("setup-roles", ["--superuser-url", self._url(SUPERUSER)], SUPERUSER)
        self.run("migrate", [], OWNER)

    def sql(self, statement):
        """Rows of `statement` as the superuser, one line each. Use it only for what no API offers."""
        return subprocess.run(
            ["docker", "exec", "--interactive", self.container, "psql", "-h", "127.0.0.1", "-U", SUPERUSER, "-d", DATABASE,
             "--no-psqlrc", "--tuples-only", "--no-align", "--set", "ON_ERROR_STOP=1"],
            input=statement, capture_output=True, text=True, check=True).stdout.splitlines()

    def environment(self, role, **extra):
        """A process of this Deployment gets these settings and nothing of the caller's own Aidash."""
        inherited = {key: os.environ[key] for key in ("PATH", "HOME", "RUST_BACKTRACE") if key in os.environ}
        return {**inherited, "RUST_LOG": os.environ.get("RUST_LOG", "info"), "DATABASE_URL": self._url(role),
                "REINHARDT_WORKLOAD__DATABASE_AUTH_MODE": "local",
                "REINHARDT_SECRET_KEY": "acceptance-framework-key-only", **extra}

    def run(self, command, arguments, role):
        with open(EVIDENCE / f"{self.name}-{command}.log", "w") as log:
            subprocess.run([str(self.manage), command, *arguments], cwd=self.state, env=self.environment(role),
                           stdout=log, stderr=log, check=True, timeout=600)

    def launch(self, label, command, environment, cwd):
        log = open(EVIDENCE / f"{self.name}-{label}-{len(self.children)}.log", "w")  # noqa: SIM115 - closed by __exit__
        self.files.append(log)
        child = subprocess.Popen([str(part) for part in command], cwd=cwd, env=environment, stdout=log, stderr=log)
        child.log = pathlib.Path(log.name)
        self.children.append(child)
        return child

    def started(self, child, url):
        def up():
            assert child.poll() is None, f"{child.log.name} ended with {child.returncode}:\n{child.log.read_text()[-4000:]}"
            return answers(url)
        wait_for(up, label=url)

    def _start_server(self):
        port = free_port()
        self.backend = self.base = f"http://127.0.0.1:{port}"
        if self.dashboard:
            web_port = free_port()
            self.base = f"http://127.0.0.1:{web_port}"
        self.settings = {
            "AIDASH_BLOB_DIR": str(self.state / "blobs"),
            "AIDASH_PROVIDER_STORE_MASTER_KEY": secrets.token_hex(32),
            "AIDASH_PROVIDER_FINGERPRINT_KEY": secrets.token_hex(32),
            "AIDASH_DESKTOP_ACCESS_SECONDS": "900",
            **oidc_environment(self.issuer, self.base),
        }
        server = self.launch("server", [self.binary, "server"],
                             self.environment(SERVER, AIDASH_LISTEN=f"127.0.0.1:{port}", **self.settings), self.state)
        self.started(server, self.backend + "/auth/config")
        if self.dashboard:
            web = ROOT / "web"
            assert (web / "dist/index.html").is_file(), "build the dashboard first: npm run build --prefix web"
            preview = self.launch(
                "dashboard", ["node", web / "node_modules/vite/bin/vite.js", "preview", "--host", "127.0.0.1",
                              "--port", str(web_port), "--strictPort"],
                {**os.environ, "AIDASH_BACKEND": self.backend}, web)
            self.started(preview, self.base + "/auth/config")

    def person(self, subject):
        return Person(BrowserSession(self.base, self.base, self.issuer).login(subject))

    def worker(self, model, slots, **extra):
        """Start one Worker that may call `model` without a key and nothing else outside this host."""
        scratch = self.state / f"scratch-{len(self.children)}"
        scratch.mkdir()
        unreachable = {name: "http://127.0.0.1:1" for name in ("HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY")}
        return self.launch("worker", [self.binary, "worker"], self.environment(
            WORKER, AIDASH_WORKER_SLOTS=str(slots), AIDASH_SCRATCH_DIR=str(scratch),
            AIDASH_KEYLESS_PRIVATE_ORIGINS=model.origin, NO_PROXY="127.0.0.1", **unreachable,
            **{**self.settings, **extra}), self.state)

    def agent(self, person, model, name, instructions):
        return scripted_agent(self.sql, person, model.origin, name, instructions)
