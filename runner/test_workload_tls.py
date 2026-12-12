"""Verify the HTTP role and Cell check *after* a mutually authenticated TLS handshake."""
import http.client
from pathlib import Path
import socket
import ssl
import subprocess
import tempfile
import threading
from types import SimpleNamespace
import unittest

from control import Handler
from workload_tls import WorkloadServer


class WorkloadCertificates:
    def __init__(self, case):
        folder = tempfile.TemporaryDirectory()
        case.addCleanup(folder.cleanup)
        self.root = Path(folder.name)
        self.key('root')
        self.openssl('req', '-x509', '-new', '-key', 'root.key', '-days', '1', '-subj', '/CN=root',
                     '-addext', 'basicConstraints=critical,CA:TRUE,pathlen:1',
                     '-addext', 'keyUsage=critical,keyCertSign,cRLSign', '-out', 'ca.pem')
        self.issue('issuer', '/CN=issuer', 'ca.pem', 'root.key',
                   'basicConstraints=critical,CA:TRUE,pathlen:0\nkeyUsage=critical,keyCertSign,cRLSign')
        for role, cell in [('runner', 'a'), ('runner', 'b'), ('server', None), ('worker', 'a'),
                           ('worker', 'b'), ('memory-recovery', 'a'), ('activity', 'a'), ('egress-gateway', 'a'), ('preview-gateway', 'a')]:
            name = role + ('.' + cell if cell else '')
            subject = ('/OU=' + cell if cell else '') + '/CN=' + role
            self.issue(name, subject, 'issuer.crt', 'issuer.key',
                       'basicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature\n'
                       'extendedKeyUsage=clientAuth,serverAuth\nsubjectAltName=DNS:' + name + '.workload.aidash.internal')
            folder = self.root / name
            folder.mkdir()
            (folder / 'tls.crt').write_bytes((self.root / (name + '.crt')).read_bytes() + (self.root / 'issuer.crt').read_bytes())
            (folder / 'tls.key').write_bytes((self.root / (name + '.key')).read_bytes())
            (folder / 'ca.pem').write_bytes((self.root / 'ca.pem').read_bytes())

    def openssl(self, *args):
        subprocess.run(['openssl', *args], cwd=self.root, check=True, capture_output=True)

    def key(self, name):
        self.openssl('genpkey', '-algorithm', 'EC', '-pkeyopt', 'ec_paramgen_curve:P-256', '-out', name + '.key')

    def issue(self, name, subject, ca, key, extensions):
        self.key(name)
        self.openssl('req', '-new', '-key', name + '.key', '-subj', subject, '-out', 'req')
        (self.root / 'ext').write_text(extensions + '\nsubjectKeyIdentifier=hash\nauthorityKeyIdentifier=keyid\n')
        self.openssl('x509', '-req', '-in', 'req', '-CA', ca, '-CAkey', key,
                     '-days', '1', '-extfile', 'ext', '-out', name + '.crt')


class WorkloadHttpTest(unittest.TestCase):
    def test_authenticated_callers_of_each_runner(self):
        self.root = WorkloadCertificates(self).root
        for cell in ('a', 'b'):
            with WorkloadServer(('127.0.0.1', 0), Handler, self.root / ('runner.' + cell)) as server:
                server.runner = SimpleNamespace(activity=lambda: {'busy': False})
                thread = threading.Thread(target=server.serve_forever)
                thread.start()
                try:
                    for name, expected in [('server', 200), ('worker.a', 200 if cell == 'a' else 403),
                                           ('worker.b', 200 if cell == 'b' else 403),
                                           ('egress-gateway.a', 403), ('preview-gateway.a', 403), ('memory-recovery.a', 403), ('activity.a', 200 if cell == 'a' else 403), ('activity.a/private', 403), ('activity.a/post', 403)]:
                        with self.subTest(listener=cell, caller=name):
                            context = ssl.create_default_context(cafile=self.root / 'ca.pem')
                            peer = self.root / name.split('/')[0]
                            context.load_cert_chain(peer / 'tls.crt', peer / 'tls.key')
                            hostname = 'runner.' + cell + '.workload.aidash.internal'
                            with context.wrap_socket(socket.create_connection(server.server_address, 3), server_hostname=hostname) as sock:
                                route = b'GET /v1/activity' if '/' not in name else (b'GET /v1/health' if name.endswith('/private') else b'POST /v1/activity')
                                sock.sendall(route + b' HTTP/1.1\r\nHost: runner\r\nConnection: close\r\n\r\n')
                                response = http.client.HTTPResponse(sock)
                                response.begin()
                                self.assertEqual(response.status, expected)
                                response.read()
                finally:
                    server.shutdown()
                    thread.join()
