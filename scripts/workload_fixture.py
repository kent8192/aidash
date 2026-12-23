"""TLS fixtures for the disposable local Runner acceptance installations."""
import http.client
import json
import os
from pathlib import Path
import shutil
import socket
import ssl
import subprocess
import tempfile
import urllib.request


def certificates(directory, *, infrastructure=False, workers=False):
    """Only the provisioning process holds the test CA keys."""
    with tempfile.TemporaryDirectory(dir=directory) as tmp:
        ca = Path(tmp)

        def openssl(*args):
            subprocess.run(["openssl", *args], cwd=ca, capture_output=True, check=True)

        def key(name):
            openssl("genpkey", "-algorithm", "EC", "-pkeyopt", "ec_paramgen_curve:P-256", "-out", name + ".key")

        key("root")
        openssl("req", "-new", "-x509", "-key", "root.key", "-days", "1", "-subj", "/CN=fixture",
                "-addext", "subjectKeyIdentifier=hash",
                "-addext", "basicConstraints=critical,CA:TRUE,pathlen:1", "-addext", "keyUsage=critical,keyCertSign", "-out", "root.crt")
        profiles = [
            ("issuer", "/CN=fixture-issuer", "root", "basicConstraints=critical,CA:TRUE,pathlen:0\nkeyUsage=critical,keyCertSign"),
            ("runner", "/OU=default/CN=runner", "issuer", "subjectAltName=DNS:runner.default.workload.aidash.internal"),
            ("server", "/CN=server", "issuer", "subjectAltName=DNS:server.workload.aidash.internal"),
        ]
        if infrastructure:
            profiles = [profiles[0], *[
                (role, f"/OU=default/CN={role}", "issuer",
                 f"subjectAltName=DNS:{role}.default.workload.aidash.internal,IP:127.0.0.1,DNS:localhost")
                for role in ("postgres", "nats")
            ]]
        if workers:
            profiles.append(("worker", "/OU=default/CN=worker", "issuer",
                             "subjectAltName=DNS:worker.default.workload.aidash.internal"))
        for name, subject, signer, extensions in profiles:
            key(name)
            openssl("req", "-new", "-key", name + ".key", "-subj", subject, "-out", "request")
            (ca / "extensions").write_text(extensions + "\nsubjectKeyIdentifier=hash\nauthorityKeyIdentifier=keyid:always\n")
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

def prepare_services(directory, *, workers=False):
    """Provision only this disposable fixture, before either service starts."""
    directory.mkdir(mode=0o700, parents=True, exist_ok=True)
    if any(directory.iterdir()):
        raise ValueError("fixture certificate directory must be empty")
    directory.chmod(0o700)
    root, key = certificates(directory, infrastructure=True, workers=workers)
    (directory / "ca.pem").write_bytes(root)
    with open(directory / "root.key", "xb", opener=lambda path, flags: os.open(path, flags, 0o600)) as out:
        out.write(key)
    postgres = directory / "postgres"
    (postgres / "hba").write_text("local all aidash peer map=bootstrap\n"
                                  "hostssl all all all cert clientname=DN map=workloads\nhost all all all reject\n")
    ident = ('bootstrap postgres aidash\nbootstrap root aidash\n'
             'workloads "CN=server" aidash_server\nworkloads "CN=migration" aidash_owner\n')
    nats_users = ["server.workload.aidash.internal", "migration.workload.aidash.internal"]
    if workers:
        ident += 'workloads "CN=worker,OU=default" aidash_worker\n'
        nats_users.append("worker.default.workload.aidash.internal")
    (postgres / "ident").write_text(ident)
    (directory / "nats" / "nats.conf").write_text(json.dumps({
        "port": 4222, "jetstream": {"store_dir": "/data"},
        "tls": {"cert_file": "/fixture/tls.crt", "key_file": "/fixture/tls.key",
                "ca_file": "/fixture/ca.pem", "verify_and_map": True},
        "authorization": {"users": [{"user": user} for user in nats_users]},
    }))


def issuer_environment(root, material):
    """Give each host-side server or migration process its own issuing key and leaf."""
    material.mkdir(mode=0o700)
    descriptor = material / "issuer.json"
    descriptor.write_text(json.dumps({"listen": "127.0.0.1:0", "root_certificate": str(root / "ca.pem"),
                                     "root_key": {"file": str(root / "root.key")}, "material": str(material),
                                     "authentication": {"kind": "compose", "keys": []}}))
    return {"AIDASH_WORKLOAD_ISSUER_FILE": str(descriptor), "AIDASH_WORKLOAD_DIR": str(material)}


if __name__ == "__main__":
    import argparse
    parser = argparse.ArgumentParser(description="Prepare the isolated PostgreSQL and NATS test certificates.")
    parser.add_argument("directory", type=Path)
    prepare_services(parser.parse_args().directory.resolve())
