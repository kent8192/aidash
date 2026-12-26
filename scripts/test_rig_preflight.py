import http.server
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
        documents = self.documents = {}

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self):
                self.send_response(200)
                self.end_headers()
                self.wfile.write(json.dumps(documents[self.path]).encode())

        server = http.server.HTTPServer(("127.0.0.1", 0), Handler)
        self.addCleanup(server.server_close)
        context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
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
