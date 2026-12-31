"""The headless browser session logs people in through the fixture issuer."""
import base64
import hashlib
import http.server
import json
import pathlib
import socket
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import urllib.parse
import urllib.request

import oidc_fixture


class FakeAidash(http.server.BaseHTTPRequestHandler):
    """Just enough of /auth/* to drive a session."""

    origin = ""
    issuer = ""
    verifier = "v" * 43
    people = []
    granted = {}

    def log_message(self, *_):
        pass

    def reply(self, status, body=None, headers=()):
        raw = body.encode() if isinstance(body, str) else b"" if body is None else json.dumps(body).encode()
        self.send_response(status)
        for name, value in headers:
            self.send_header(name, value)
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def signed_in(self):
        return self.headers["Cookie"] == "aidash-session=s1; aidash-csrf=c1" and self.headers["X-Aidash-CSRF"] == "c1"

    def do_GET(self):
        path = urllib.parse.urlsplit(self.path)
        if path.path == "/auth/oidc/callback":
            assert self.headers["Cookie"] == "aidash-login=l"
            code = urllib.parse.parse_qs(path.query)["code"][0]
            form = urllib.parse.urlencode({"grant_type": "authorization_code", "code": code, "code_verifier": self.verifier,
                                           "redirect_uri": self.origin + path.path}).encode()
            with urllib.request.urlopen(urllib.request.Request(self.issuer + "/token", data=form)) as token:
                claims = json.load(token)["id_token"].split(".")[1]
            self.people.append(json.loads(base64.urlsafe_b64decode(claims + "=" * (-len(claims) % 4))))
            self.reply(303, headers=[("Set-Cookie", "aidash-login=; Max-Age=0"),
                                     ("Set-Cookie", "aidash-session=s1; HttpOnly"), ("Set-Cookie", "aidash-csrf=c1")])
        elif path.path == "/auth/desktop/authorize" and self.signed_in():
            self.reply(200, '<form><input type="hidden" name="request" value="r1"><input type="hidden" name="csrf" value="c1"></form>')
        else:
            self.reply(404)

    def do_POST(self):
        assert self.headers["Origin"] == self.origin
        raw = self.rfile.read(int(self.headers["Content-Length"])).decode()
        if self.path == "/auth/oidc/start":
            challenge = oidc_fixture.base64url(hashlib.sha256(self.verifier.encode()).digest())
            query = urllib.parse.urlencode({
                "client_id": oidc_fixture.CLIENT_ID, "code_challenge_method": "S256", "code_challenge": challenge,
                "nonce": "n", "state": "s", "redirect_uri": self.origin + "/auth/oidc/callback"})
            self.reply(200, {"authorization_url": f"{self.issuer}/authorize?{query}"}, [("Set-Cookie", "aidash-login=l")])
        elif self.path == "/auth/desktop/start":
            self.granted.update(json.loads(raw))
            self.reply(200, {"authorization_url": f"{self.origin}/auth/desktop/authorize?request=r1"})
        elif self.path == "/auth/desktop/authorize" and self.signed_in():
            assert urllib.parse.parse_qs(raw) == {"request": ["r1"], "csrf": ["c1"]}, raw
            self.reply(303, headers=[("Location", f"{self.granted['redirect_uri']}?code=d1&state={self.granted['state']}")])
        elif self.path == "/auth/desktop/exchange":
            proof = json.loads(raw)
            challenge = oidc_fixture.base64url(hashlib.sha256(proof["verifier"].encode()).digest())
            assert (proof["code"], proof["state"], challenge) == ("d1", self.granted["state"], self.granted["code_challenge"])
            self.reply(200, {"access_token": "desktop-token"})
        else:
            self.reply(404)


class BrowserSessionTests(unittest.TestCase):
    def setUp(self):
        directory = self.enterContext(tempfile.TemporaryDirectory())
        self.provider = self.enterContext(oidc_fixture.IdentityProvider(pathlib.Path(directory)))
        server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), FakeAidash)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.server_close)
        self.addCleanup(server.shutdown)
        self.base = f"http://127.0.0.1:{server.server_port}"
        FakeAidash.issuer, FakeAidash.origin, FakeAidash.people = self.provider.issuer, self.base, []

    def test_a_person_signs_in_with_the_claims_their_account_is_made_from(self):
        session = oidc_fixture.BrowserSession(self.base, self.base, self.provider).login("alice")

        person, = FakeAidash.people
        self.assertEqual((person["sub"], person["name"], person["email"], person["email_verified"]),
                         ("alice", "alice", "alice@example.test", True))
        self.assertEqual(session.headers(), {"Origin": self.base, "Cookie": "aidash-session=s1; aidash-csrf=c1",
                                             "X-Aidash-CSRF": "c1"})
        self.assertEqual(self.provider.calls["exchange"], 1)
        with self.assertRaisesRegex(RuntimeError, "/missing answered 404"):
            session.api("/missing")

    def test_a_desktop_token_is_granted_through_the_consent_page(self):
        session = oidc_fixture.BrowserSession(self.base, self.base, self.provider).login("alice")

        self.assertEqual(session.desktop_token(), "desktop-token")
        self.assertEqual(FakeAidash.granted["redirect_uri"], oidc_fixture.DESKTOP_REDIRECT)


def authorize(issuer, **extra):
    """The subject the issuer signs in for one authorization request."""
    query = urllib.parse.urlencode({"client_id": oidc_fixture.CLIENT_ID, "code_challenge_method": "S256",
                                    "code_challenge": "c", "nonce": "n", "state": "s",
                                    "redirect_uri": "https://127.0.0.1:1/auth/oidc/callback", **extra})
    status, headers, _ = oidc_fixture._send(urllib.request.Request(f"{issuer}/authorize?{query}"))
    assert status == 307, status
    return urllib.parse.parse_qs(urllib.parse.urlsplit(headers["Location"]).query)["code"][0]


class IssuerTests(unittest.TestCase):
    def test_only_the_sign_in_callback_of_this_host_receives_a_code(self):
        with tempfile.TemporaryDirectory() as directory, oidc_fixture.IdentityProvider(pathlib.Path(directory)) as provider:
            for redirect, status in (("http://127.0.0.1:1/auth/oidc/callback", 307), ("https://example.test/auth/oidc/callback", 400),
                                     ("http://127.0.0.1:1/callback", 400)):
                query = urllib.parse.urlencode({"client_id": oidc_fixture.CLIENT_ID, "code_challenge_method": "S256",
                                                "code_challenge": "c", "nonce": "n", "state": "s", "redirect_uri": redirect})
                answer = oidc_fixture._send(urllib.request.Request(f"{provider.issuer}/authorize?{query}"))
                self.assertEqual(answer[0], status, redirect)

    def test_login_hint_names_the_person_and_its_absence_the_default(self):
        with tempfile.TemporaryDirectory() as directory, oidc_fixture.IdentityProvider(pathlib.Path(directory)) as provider:
            hinted = authorize(provider.issuer, login_hint="carol")
            plain = authorize(provider.issuer)

            self.assertEqual(provider.codes[hinted]["subject"], "carol")
            self.assertEqual(provider.codes[plain]["subject"], oidc_fixture.DEFAULT_SUBJECT)

    def test_a_pod_issuer_names_the_url_its_relays_answer_at_and_reaches_through_one(self):
        with tempfile.TemporaryDirectory() as directory:
            key = oidc_fixture.generate_key(pathlib.Path(directory) / "given.pem")
            with socket.socket() as listener:
                listener.bind(("127.0.0.1", 0))
                port = listener.getsockname()[1]
            issuer = f"http://127.0.0.1:{port}/issuer"
            with oidc_fixture.IdentityProvider(key=key, issuer=issuer) as provider:
                upstream = f"127.0.0.1:{provider.server.server_port}"
                relay = subprocess.Popen([sys.executable, "-c", oidc_fixture.RELAY, str(port), upstream])
                self.addCleanup(relay.wait, 10)
                self.addCleanup(relay.terminate)
                for _ in range(100):
                    self.assertIsNone(relay.poll(), "the relay exited")
                    try:
                        socket.create_connection(("127.0.0.1", port), timeout=0.1).close()
                        break
                    except OSError:
                        time.sleep(0.05)

                with urllib.request.urlopen(issuer + "/.well-known/openid-configuration", timeout=5) as response:
                    discovery = json.load(response)
                code = authorize(issuer, login_hint="dave")

                self.assertEqual(provider.key, key)
                self.assertEqual(discovery["issuer"], issuer)
                self.assertEqual(discovery["authorization_endpoint"], issuer + "/authorize")
                claims = provider.token("n", provider.codes[code]["subject"]).split(".")[1]
                claims = json.loads(base64.urlsafe_b64decode(claims + "=" * (-len(claims) % 4)))
                self.assertEqual((claims["iss"], claims["sub"]), (issuer, "dave"))

    def test_the_relay_sidecar_runs_inline_and_forwards_to_the_issuer_service(self):
        container = oidc_fixture.relay_container(4100, "oidc:8000", "python:3.13-slim")

        self.assertEqual(container["command"], ["python3", "-c", oidc_fixture.RELAY, "4100", "oidc:8000"])
        self.assertNotIn("volumeMounts", container)


if __name__ == "__main__":
    unittest.main()
