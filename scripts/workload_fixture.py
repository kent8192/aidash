"""TLS fixtures for the disposable local Runner acceptance installations."""
import http.client
from pathlib import Path
import shutil
import socket
import ssl
import subprocess
import tempfile
import urllib.request


def certificates(directory):
    """Only the provisioning process holds the test CA keys."""
    with tempfile.TemporaryDirectory(dir=directory) as tmp:
        ca = Path(tmp)

        def openssl(*args):
            subprocess.run(["openssl", *args], cwd=ca, capture_output=True, check=True)

        def key(name):
            openssl("genpkey", "-algorithm", "EC", "-pkeyopt", "ec_paramgen_curve:P-256", "-out", name + ".key")

        key("root")
        openssl("req", "-new", "-x509", "-key", "root.key", "-days", "1", "-subj", "/CN=fixture",
                "-addext", "basicConstraints=critical,CA:TRUE,pathlen:1", "-addext", "keyUsage=critical,keyCertSign", "-out", "root.crt")
        for name, subject, signer, extensions in [
            ("issuer", "/CN=fixture-issuer", "root", "basicConstraints=critical,CA:TRUE,pathlen:0\nkeyUsage=critical,keyCertSign"),
            ("runner", "/OU=default/CN=runner", "issuer", "subjectAltName=DNS:runner.default.workload.aidash.internal"),
            ("server", "/CN=server", "issuer", "subjectAltName=DNS:server.workload.aidash.internal"),
        ]:
            key(name)
            openssl("req", "-new", "-key", name + ".key", "-subj", subject, "-out", "request")
            (ca / "extensions").write_text(extensions)
            openssl("x509", "-req", "-in", "request", "-CA", signer + ".crt", "-CAkey", signer + ".key",
                    "-days", "1", "-extfile", "extensions", "-out", name + ".crt")
            if name != "issuer":
                target = directory / name
                target.mkdir(mode=0o700)
                shutil.copy(ca / (name + ".key"), target / "tls.key")
                shutil.copy(ca / "root.crt", target / "ca.pem")
                (target / "tls.crt").write_bytes((ca / (name + ".crt")).read_bytes() + (ca / "issuer.crt").read_bytes())
        # The chart fixture runs the real bootstrap issuer as the server identity.
        return (ca / "root.crt").read_bytes(), (ca / "root.key").read_bytes()


def client(directory):
    class LoopbackHTTPS(http.client.HTTPSConnection):
        def connect(self):
            # Route only this test name to its local port-forward. TLS still
            # verifies the permanent DNS name, including the hostname check.
            if self.host != "runner.default.workload.aidash.internal":
                raise ValueError("unexpected Runner hostname")
            raw = socket.create_connection(("127.0.0.1", self.port), self.timeout)
            self.sock = self._context.wrap_socket(raw, server_hostname=self.host)

    class Transport(urllib.request.HTTPSHandler):
        def https_open(self, request):
            return self.do_open(LoopbackHTTPS, request, context=self._context)

    context = ssl.create_default_context(cafile=directory / "ca.pem")
    context.load_cert_chain(directory / "tls.crt", directory / "tls.key")
    return urllib.request.build_opener(urllib.request.ProxyHandler({}), Transport(context=context))
