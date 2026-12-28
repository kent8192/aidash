import http.server
import http.client
from contextlib import closing
import io
import json
from pathlib import Path
import ssl
import subprocess
import tempfile
import threading
import unittest
from unittest.mock import patch

import rig_preflight


class Preflight(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        key, cert = (Path(tmp.name) / item for item in ("key", "cert"))
        subprocess.run(["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes",
                        "-subj", "/CN=localhost", "-addext", "subjectAltName=DNS:localhost",
                        "-days", "1", "-keyout", key, "-out", cert],
                       check=True, stderr=subprocess.PIPE)
        self.key, self.cert = key, cert
        documents = self.documents = {}
        posts = self.posts = []

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_POST(self):
                posts.append(self.path)
                self.send_response(201)
                self.send_header("Set-Cookie", "session=active")
                self.end_headers()

            def do_GET(self):
                if self.path == "/progress" and self.headers.get("Cookie") != "session=active":
                    self.send_error(401)
                    return
                self.send_response(200)
                self.end_headers()
                self.wfile.write(json.dumps(documents[self.path]).encode())

        server = http.server.HTTPServer(("127.0.0.1", 0), Handler)
        self.addCleanup(server.server_close)
        self.server = server
        context = self.context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        context.load_cert_chain(cert, key)
        server.socket = context.wrap_socket(server.socket, server_side=True)
        threading.Thread(target=server.serve_forever, daemon=True).start()
        self.addCleanup(server.shutdown)
        origin = f"https://localhost:{server.server_port}"
        self.documents["/healthz"] = {"status": "ok"}
        self.discovery = self.documents["/.well-known/openid-configuration"] = {
            "issuer": origin, "authorization_endpoint": origin + "/authorize",
            "token_endpoint": origin + "/token", "jwks_uri": origin + "/keys",
        }
        self.argv = ["preflight", "--service", origin, "--issuer", origin, "--nats-monitor",
                     origin, "--ca-file", str(cert), "--min-seconds", "600"]

    @patch("rig_preflight.subprocess.run")
    def test_checks_the_live_certificate_and_discovery_on_each_invocation(self, ready):
        def refused(message):
            with patch("sys.stderr", new_callable=io.StringIO) as errors:
                with self.assertRaises(SystemExit) as failure:
                    rig_preflight.main()
                self.assertEqual(failure.exception.code, 1)
                self.assertIn(message, errors.getvalue())

        with patch("sys.argv", self.argv):
            rig_preflight.main()
            self.argv[-1] = "172800"
            refused("renew the TLS certificate")
            self.argv[-1] = "600"
            self.discovery["issuer"] += "/stale"
            refused("different issuer")
            self.documents["/healthz"]["status"] = "error"
            refused("NATS is unhealthy")
            ready.side_effect = subprocess.CalledProcessError(2, "pg_isready")
            refused("pg_isready")

    def test_stale_launcher_and_invalid_discovery_cannot_pass_with_a_live_issuer(self):
        with patch("rig_preflight.subprocess.run"), patch("sys.stderr", new_callable=io.StringIO) as errors:
            with patch("sys.argv", self.argv + ["--issuer-script", str(self.cert.parent / "missing.py")]):
                with self.assertRaises(SystemExit) as failure:
                    rig_preflight.main()
                self.assertEqual(failure.exception.code, 1)
                self.assertIn("issuer script", errors.getvalue())

    @patch("rig_preflight.subprocess.run")
    def test_invalid_discovered_endpoint(self, ready):
        with patch("sys.stderr", new_callable=io.StringIO) as errors:
            self.discovery["token_endpoint"] = "missing"
            with patch("sys.argv", self.argv), self.assertRaises(SystemExit):
                rig_preflight.main()
            self.assertIn("endpoint", errors.getvalue())

    def test_renewal_keeps_the_existing_session_without_a_second_submission(self):
        def probe(minimum):
            args = self.argv.copy()
            args[-1] = str(minimum)
            with patch("rig_preflight.subprocess.run"), patch("sys.argv", args):
                rig_preflight.main()

        def request(method, path, headers):
            client = http.client.HTTPSConnection("localhost", self.server.server_port, timeout=5,
                                                 context=ssl.create_default_context(cafile=self.cert))
            with closing(client):
                client.request(method, path, headers=headers)
                response = client.getresponse()
                response.read()
                return response

        probe(600)
        session = request("POST", "/submit", {}).getheader("Set-Cookie")
        self.documents["/progress"] = {"root": "original"}
        subprocess.run(["openssl", "req", "-x509", "-newkey", "rsa:2048", "-nodes",
                        "-subj", "/CN=localhost", "-addext", "subjectAltName=DNS:localhost",
                        "-days", "3", "-keyout", self.key, "-out", self.cert],
                       check=True, stderr=subprocess.PIPE)
        self.context.load_cert_chain(self.cert, self.key)
        probe(172800)
        self.assertEqual(request("GET", "/progress", {"Cookie": session}).status, 200)
        self.assertEqual(self.posts, ["/submit"])
