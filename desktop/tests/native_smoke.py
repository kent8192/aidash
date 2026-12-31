"""Exercise the packaged Tauri binary using real Linux WebKitGTK and Secret Service.
The HTTP/OIDC broker is a deterministic fixture; Google's service is not used.
The API replays the responses that `desktopScene()` in scene.mjs wrote down.
"""

import base64
import hashlib
import http.server
import json
from pathlib import Path
import subprocess
import threading
import time
import urllib.error
import urllib.parse
import urllib.request
import uuid

ARTIFACTS = Path(__file__).resolve().parents[1] / "artifacts"
SCENE = json.loads((ARTIFACTS / "scene.json").read_text())
# The English words of the interface that this suite looks for.
LABELS = json.loads(Path(__file__).with_name("labels.json").read_text())
ACCOUNT = f'button[aria-label="{LABELS["account"]}"]'
SERVERS = []


class Fixture(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_):
        pass  # Do not log callback URLs or credentials.

    def reply(self, status=200, value=None, extra=None, body=None):
        body = json.dumps(value).encode() if body is None else body
        self.send_response(status)
        self.send_header(
            "Content-Type", (extra or {}).get("Content-Type", "application/json")
        )
        self.send_header("Cache-Control", "no-store")
        origin = self.headers.get("Origin")
        if origin in ("tauri://localhost", "http://tauri.localhost"):
            self.send_header("Access-Control-Allow-Origin", origin)
        self.send_header("Access-Control-Allow-Headers", "authorization,content-type")
        self.send_header("Access-Control-Allow-Methods", "GET,POST,OPTIONS")
        for name, value in (extra or {}).items():
            if name != "Content-Type":
                self.send_header(name, value)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_OPTIONS(self):
        self.reply(204, body=b"")

    def do_POST(self):
        data = json.loads(
            self.rfile.read(int(self.headers.get("Content-Length", 0))) or b"{}"
        )
        if self.path == "/auth/desktop/start":
            request = str(uuid.uuid4())
            self.server.pending[request] = data
            self.reply(
                value={
                    "authorization_url": f"http://127.0.0.1:{self.server.server_port}/auth/desktop/authorize?request={request}"
                }
            )
        elif self.path == "/auth/desktop/exchange":
            pending = self.server.codes.pop(data["code"])
            assert pending["state"] == data["state"]
            assert pending["redirect_uri"] == data["redirect_uri"]
            assert pending["code_challenge"] == base64.urlsafe_b64encode(
                hashlib.sha256(data["verifier"].encode()).digest()
            ).decode().rstrip("=")
            self.server.logins += 1
            self.tokens("aidash_refresh_" + uuid.uuid4().hex * 2)
        elif self.path == "/auth/desktop/refresh":
            self.server.refresh_requests += 1
            if data["refresh_token"] not in self.server.refresh:
                self.reply(401, {})
            else:
                self.server.renewals += 1
                self.tokens(data["next_token"])
        elif self.path == "/auth/desktop/revoke":
            self.server.revoke_requests += 1
            self.server.revocations += 1
            self.server.refresh.clear()
            self.server.access = None
            self.reply(204, body=b"")
        elif self.path == "/auth/activity":
            self.reply(204, body=b"")
        else:
            self.reply(404, {})

    def tokens(self, refresh):
        self.server.access = "aidash_desktop_" + uuid.uuid4().hex * 2
        self.server.refresh.add(refresh)
        self.reply(
            value={
                "access_token": self.server.access,
                "refresh_token": refresh,
                "expires_in": 300,
            }
        )

    def do_GET(self):
        path = urllib.parse.urlparse(self.path)
        if path.path == "/auth/config":
            self.reply(
                value={"enabled": True, "provider": "google", "desktop_protocol": 2}
            )
            return
        if path.path == "/auth/desktop/authorize":
            request = urllib.parse.parse_qs(path.query)["request"][0]
            pending = self.server.pending.pop(request)
            code = uuid.uuid4().hex * 2
            self.server.codes[code] = pending
            self.reply(
                302,
                {},
                {
                    "Location": pending["redirect_uri"]
                    + "?"
                    + urllib.parse.urlencode({"code": code, "state": pending["state"]})
                },
            )
            return
        authorization = self.headers.get("Authorization")
        signed_in = (
            self.server.access is not None
            and authorization == "Bearer " + self.server.access
        )
        self.server.requests.append(
            {
                "path": self.path,
                "cookie": self.headers.get("Cookie"),
                # A credential that another server or an earlier login gave.
                "foreign": authorization is not None and not signed_in,
            }
        )
        if not signed_in:
            self.reply(401, {})
        elif self.path in SCENE:
            self.reply(value=SCENE[self.path])
        else:
            self.reply(404, {})


def fixture(port):
    server = http.server.ThreadingHTTPServer(("127.0.0.1", port), Fixture)
    server.pending, server.codes = {}, {}
    server.access = None
    server.refresh, server.requests = set(), []
    server.logins = server.renewals = server.revocations = 0
    server.refresh_requests = server.revoke_requests = 0
    threading.Thread(target=server.serve_forever, daemon=True).start()
    SERVERS.append(server)
    return server


def webdriver(method, path, data=None):
    request = urllib.request.Request(
        "http://127.0.0.1:4444" + path,
        data=None if data is None else json.dumps(data).encode(),
        method=method,
        headers={"Content-Type": "application/json"},
    )
    try:
        with urllib.request.urlopen(request, timeout=40) as response:
            result = json.load(response)["value"]
    except urllib.error.HTTPError as error:
        raise AssertionError(error.read().decode()) from error
    if isinstance(result, dict) and result.get("error"):
        raise AssertionError(result)
    return result


def wait(fn, description, timeout=30):
    deadline = time.monotonic() + timeout
    last = None
    while time.monotonic() < deadline:
        try:
            value = fn()
            if value:
                return value
        except Exception as error:
            last = error
        time.sleep(0.2)
    raise AssertionError(f"Timed out: {description}: {last}")


class Browser:
    def __init__(self):
        result = webdriver(
            "POST",
            "/session",
            {
                "capabilities": {
                    "alwaysMatch": {
                        "tauri:options": {"application": "/build/debug/aidash-desktop"}
                    }
                }
            },
        )
        self.id = result["sessionId"]

    def js(self, script, *args):
        return webdriver(
            "POST",
            f"/session/{self.id}/execute/sync",
            {"script": script, "args": list(args)},
        )

    def async_js(self, script, *args):
        return webdriver(
            "POST",
            f"/session/{self.id}/execute/async",
            {"script": script, "args": list(args)},
        )

    def text(self):
        return self.js("return document.body.innerText")

    def wait_for(self, text):
        wait(lambda: text in self.text(), text)

    def button(self, text):
        wait(
            lambda: self.js(
                'const b=[...document.querySelectorAll("button")].find(b=>b.textContent.trim()===arguments[0]); if(b && !b.disabled){b.click(); return true} return false',
                text,
            ),
            "button " + text,
        )

    def open(self, selector, text):
        wait(
            lambda: self.js(
                "const e=[...document.querySelectorAll(arguments[0])].find(e=>e.textContent.includes(arguments[1])); if(e){e.click(); return true} return false",
                selector,
                text,
            ),
            f"{selector} with {text}",
        )

    def invoke(self, command, **args):
        result = self.async_js(
            "const done=arguments[arguments.length-1]; window.__TAURI_INTERNALS__.invoke(arguments[0],arguments[1]).then(value=>done({value}),error=>done({error:String(error)}));",
            command,
            args,
        )
        if "error" in result:
            raise AssertionError(result["error"])
        return result.get("value")

    def close(self):
        webdriver("DELETE", f"/session/{self.id}")

    def screenshot(self, name):
        image = webdriver("GET", f"/session/{self.id}/screenshot")
        (ARTIFACTS / name).write_bytes(base64.b64decode(image))


def click(browser, selector):
    wait(
        lambda: browser.js(
            "const e=document.querySelector(arguments[0]); if(e && !e.disabled){e.click(); return true} return false",
            selector,
        ),
        selector,
    )


def connect(browser, name):
    """Servers are chosen in the account menu, and beside the sign-in before it."""
    server = f'button[aria-label="{LABELS["connectTo"]}{name}"]'
    ways = f'{ACCOUNT}, button[aria-label="{LABELS["switchServer"]}"]'
    way = wait(
        lambda: browser.js(
            "return document.querySelector(arguments[0])?.ariaLabel ?? (document.querySelector(arguments[1]) && 'here')",
            ways,
            server,
        ),
        "a way to the servers",
    )
    if way != "here":
        click(browser, ways)
    if way == LABELS["account"]:
        browser.button(LABELS["manageServers"])
    click(browser, server)


def sign_in(browser):
    browser.button(LABELS["signIn"])
    wait(
        lambda: browser.js(
            """return !!document.querySelector('nav a[href$="/tasks"]')"""
        ),
        "signed-in dashboard",
    )


KINDS = tuple(
    LABELS[kind]
    for kind in (
        "claim",
        "announcement",
        "finding",
        "progress",
        "handover",
        "question",
        "candidate",
        "defect",
    )
)


def open_board(browser):
    """Opens the shared Task's Board and returns the kinds of its entries."""
    browser.open(f'button[aria-label^="{LABELS["changeWorkspace"]}"]', "")
    browser.open("a", "Research")
    browser.open("a", "Compare three papers")
    board = f'[aria-label="{LABELS["filterView"]}"] button:last-child'
    click(browser, board)
    wait(
        lambda: browser.js(
            "return document.querySelector(arguments[0]).ariaPressed === 'true'", board
        ),
        "the Board to be shown",
    )

    def kinds():
        board = browser.js(
            """return document.querySelector('[role="log"]').innerText"""
        )
        return list(KINDS) if all(kind in board for kind in KINDS) else None

    return wait(kinds, "every kind of entry on the Board")


def run():
    one, two = fixture(19081), fixture(19082)
    browser = Browser()
    print("Native session started", flush=True)
    try:
        browser.wait_for("Aidash")
        browser.js(
            'localStorage.setItem("aidash-locale","en-US"); history.replaceState({},"","/"); location.reload()'
        )
        browser.wait_for(LABELS["connectTitle"])
        # Invoke the restricted profile command; all subsequent lifecycle UI uses
        # the production adapter and native runtime, without mocked IPC.
        browser.invoke("save_connection", name="First", origin="http://127.0.0.1:19081")
        browser.js("location.reload()")
        connect(browser, "First")
        print("First profile selected", flush=True)
        sign_in(browser)
        kinds = open_board(browser)
        browser.screenshot("linux-webkitgtk-board.png")
        print("Shared Task and Board verified", flush=True)
        # Loopback HTTP sessions are intentionally not restored across a process
        # restart: the broker only issues Bearer credentials, never cookies.
        browser.close()
        browser = Browser()
        browser.wait_for(LABELS["signInTitle"])
        print("Process restart required another HTTP login", flush=True)
        assert one.logins == 1 and one.renewals == one.revocations == 0, (
            one.logins,
            one.renewals,
            one.revocations,
        )
        assert one.refresh_requests == one.revoke_requests == 0
        browser.invoke(
            "save_connection", name="Second", origin="http://127.0.0.1:19082"
        )
        browser.js("location.reload()")
        connect(browser, "Second")
        print("Second profile ready", flush=True)
        browser.wait_for(LABELS["signInTitle"])
        left = len(one.requests)
        sign_in(browser)
        open_board(browser)
        polled = "/api/inbox"
        wait(
            lambda: [r["path"] for r in two.requests].count(polled) >= 3,
            "second server's Inbox refresh",
        )
        assert len(one.requests) == left, "the server left behind was still asked"
        connect(browser, "First")
        browser.wait_for(LABELS["signInTitle"])
        sign_in(browser)
        assert one.logins == 2, "switching HTTP connections must require login"
        for server in SERVERS:
            assert not any(r["cookie"] for r in server.requests), "leaked cookies"
            assert not any(r["foreign"] for r in server.requests), "foreign token"
        # The native window cannot navigate to a remote document.
        before = browser.js("return location.href")
        browser.js('location.href="https://example.com/"')
        time.sleep(0.3)
        assert browser.js("return location.href") == before
        try:
            browser.invoke("plugin:opener|open_url", url="https://example.com/")
        except AssertionError:
            pass
        else:
            raise AssertionError("generic opener IPC was permitted")
        click(browser, ACCOUNT)
        browser.button(LABELS["signOut"])
        browser.wait_for(LABELS["signInTitle"])
        browser.close()
        browser = Browser()
        browser.wait_for(LABELS["signInTitle"])
        assert one.renewals == one.revocations == 0
        assert one.refresh_requests == one.revoke_requests == 0
        report = {
            "startup": True,
            "external_browser_fixture_login": True,
            "interactive_http_login": True,
            "no_http_refresh_or_revoke": True,
            "connection_switch": True,
            "current_device_logout_persists": True,
            "previous_server_left_alone": True,
            "board_kinds": kinds,
            "remote_navigation_blocked": True,
            "generic_native_opener_denied": True,
            "google_live": False,
            "platform": "Linux WebKitGTK / aarch64",
        }
        (ARTIFACTS / "native-results.json").write_text(json.dumps(report, indent=2))
        print(json.dumps(report, indent=2), flush=True)
    except Exception:
        browser.js(
            'const b=[...document.querySelectorAll("button")].find(b=>b.textContent.includes("Show Error")); if(b)b.click()'
        )
        print(browser.text(), flush=True)
        print(json.dumps([s.requests[-8:] for s in SERVERS]), flush=True)
        try:
            browser.screenshot("linux-failure.png")
        except Exception:
            pass
        raise
    finally:
        browser.close()
        for server in SERVERS:
            server.shutdown()


if __name__ == "__main__":
    driver = subprocess.Popen(
        ["tauri-driver"],
        stdout=open(ARTIFACTS / "driver.log", "w"),
        stderr=subprocess.STDOUT,
    )
    try:
        wait(lambda: webdriver("GET", "/status"), "WebKit driver")
        run()
    finally:
        driver.terminate()
        driver.wait(timeout=10)
