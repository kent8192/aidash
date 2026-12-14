"""Authenticate both ends of the Runner's Workload HTTP listener."""
from http.server import ThreadingHTTPServer
import logging
from pathlib import Path
import re
import ssl
import subprocess
import tempfile

from runner_journal import Rejected

SUFFIX = '.workload.aidash.internal'
CELL = re.compile(r'[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?')
ROLES = {'server', 'migration', 'worker', 'runner', 'postgres', 'nats', 'preview-gateway', 'egress-gateway', 'memory-recovery', 'activity'}
LOG = logging.getLogger('control')


def identity(dns, subject):
    """Read both names from the certificate whose chain the TLS stack verified."""
    names = [value for value in dns if value.endswith(SUFFIX)]
    if len(names) != 1:
        return None
    parts = names[0][:-len(SUFFIX)].split('.')
    role = parts[0]
    if role not in ROLES:
        return None
    if role in {'server', 'migration'}:
        return (role, None) if len(parts) == 1 and subject == [('commonName', role)] else None
    if len(parts) != 2 or not CELL.fullmatch(parts[1]):
        return None
    return (role, parts[1]) if subject == [('organizationalUnitName', parts[1]), ('commonName', role)] else None


def authorize(connection, method, path):
    if not isinstance(connection, ssl.SSLSocket):
        raise Rejected(401, 'Workload certificate required')
    own = connection.context.workload_identity
    peer = connection.getpeercert() or {}
    subject = [entry for rdn in peer.get('subject', ()) for entry in rdn]
    names = [value for kind, value in peer.get('subjectAltName', ()) if kind == 'DNS']
    caller = identity(names, subject)
    permitted = caller and (caller[0] in {'server', 'worker'} or
                            (caller[0] == 'activity' and method == 'GET' and path == '/v1/activity'))
    if not permitted or (caller[1] is not None and caller[1] != own[1]):
        LOG.warning('Workload HTTP refused caller=%r listener=%r', names, own)
        raise Rejected(403, 'Workload is not authorized to call this Runner')


class WorkloadServer(ThreadingHTTPServer):
    """Load the leaf, key and trust bundle together before accepting a new TLS client."""
    def __init__(self, address, handler, directory):
        self.directory = Path(directory)
        self.material = self.context = None
        self.refresh()
        super().__init__(address, handler)

    def refresh(self):
        paths = [self.directory / name for name in ('tls.crt', 'tls.key', 'ca.pem')]
        material = tuple((s.st_dev, s.st_ino, s.st_mtime_ns) for s in (p.stat() for p in paths))
        if self.material == material:
            return
        # Use the same leaf bytes for extracting the server's name and for its TLS context.
        with tempfile.NamedTemporaryFile() as leaf:
            leaf.write(paths[0].read_bytes())
            leaf.flush()
            # CPython's SSL certificate dictionary is the format getpeercert() returns.
            # Decode our local leaf using OpenSSL's command-line interface.
            info = subprocess.check_output(['openssl', 'x509', '-in', leaf.name, '-noout', '-subject',
                                            '-nameopt', 'RFC2253', '-ext', 'subjectAltName'], text=True)
            match = re.search(r'^subject=\s*CN=runner,OU=([a-z0-9-]+)$', info, re.M)
            names = re.findall(r'DNS:([^,\s]+)', info)
            own = identity(names, [('organizationalUnitName', match[1]), ('commonName', 'runner')]) if match else None
            if not own:
                raise ValueError('invalid Runner Workload Certificate')
            context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
            context.minimum_version = ssl.TLSVersion.TLSv1_2
            context.load_cert_chain(leaf.name, paths[1])
            context.load_verify_locations(cafile=paths[2])
            context.verify_mode = ssl.CERT_REQUIRED
            context.workload_identity = own
        self.context, self.material = context, material

    def get_request(self):
        stream, address = super().get_request()
        try:
            self.refresh()
            return self.context.wrap_socket(stream, server_side=True, do_handshake_on_connect=False), address
        except BaseException:
            stream.close()
            raise

    def process_request_thread(self, request, address):
        try:
            request.settimeout(5)
            request.do_handshake()
            request.settimeout(None)
        except OSError:
            self.shutdown_request(request)
            return
        super().process_request_thread(request, address)
