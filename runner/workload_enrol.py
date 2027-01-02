"""Enrol at process start, then renew the Workload's certificate while the service runs."""
import argparse
import http.client
import json
import logging
import os
from pathlib import Path
import secrets
import signal
import socket
import ssl
import subprocess
import tempfile
import time

LOG = logging.getLogger('workload-enrolment')
SERVER = 'server.workload.aidash.internal'


def publish(path, contents):
    path.parent.mkdir(exist_ok=True, parents=True)
    with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as tmp:
        try:
            tmp.write(contents)
            tmp.flush()
            os.replace(tmp.name, path)
        finally:
            Path(tmp.name).unlink(missing_ok=True)


def openssl(*args, data=None):
    return subprocess.run(['openssl', *args], input=data, check=True, capture_output=True).stdout


def start_key(path):
    key = secrets.token_hex(32)
    publish(path, key.encode())
    # The issuer has a read-only mount of this per-Workload volume and a different UID.
    path.chmod(0o644)
    return key


def enrol(config, material, token, root, csr):
    # Kubernetes Service addresses route connections. The verified TLS name is
    # the Deployment-wide server identity, even when an IP/Service address changes.
    context = ssl.create_default_context(cadata=root.decode())
    body = json.dumps({'identity':config['identity'], 'csr':csr.decode()}).encode()
    with socket.create_connection((config['host'], config.get('port', 8443)), timeout=10) as raw:
        with context.wrap_socket(raw, server_hostname=SERVER) as tls:
            connection = http.client.HTTPSConnection(SERVER, timeout=10, context=context)
            connection.sock = tls
            connection.request('POST', '/v1/enrol', body, {'Authorization': 'Bearer ' + token})
            response = connection.getresponse()
            if response.status != 200:
                raise ValueError('issuer HTTP status ' + str(response.status))
            chain = response.read(32769)
    if len(chain) > 32768 or chain.count(b'-----BEGIN CERTIFICATE-----') != 2:
        raise ValueError('invalid issued chain')
    leaf, issuer = chain.split(b'-----END CERTIFICATE-----', 1)
    leaf += b'-----END CERTIFICATE-----\n'
    expiry = min(ssl.cert_time_to_seconds(openssl('x509', '-noout', '-enddate', data=cert).decode().strip().split('=', 1)[1])
                 for cert in (leaf, issuer))
    if openssl('x509', '-pubkey', '-noout', data=leaf) != openssl('pkey', '-pubout', '-in', material / 'tls.key'):
        raise ValueError('issued certificate does not match the local key')
    publish(material / 'ca.pem', root)
    publish(material / 'tls.crt', chain)
    publish(material / 'expires_at', str(int(expiry)).encode())
    return expiry


def new_request(material):
    publish(material / 'tls.key', openssl('genpkey', '-algorithm', 'EC', '-pkeyopt', 'ec_paramgen_curve:P-256'))
    return openssl('req', '-new', '-key', material / 'tls.key', '-subj', '/')


def ready(material, port=None, leader_file=None):
    try:
        if int((material / 'expires_at').read_text()) <= time.time():
            return False
        if port:
            with socket.create_connection(('127.0.0.1', port), timeout=1):
                pass
        if leader_file and not Path(leader_file).is_file():
            return False
        return True
    except (OSError, ValueError):
        return False


def run(config, child_args):
    material = Path(config['material'])
    csr = new_request(material)
    token_path = Path(config['token_file'])
    if config.get('compose'):
        start_key(token_path)
    role = config['identity']['workload']
    margin = 43200 if role in {'postgres', 'nats'} else 1200
    child = None
    stopping = False
    pending_signal = None

    def stop(signum, _frame):
        nonlocal stopping, pending_signal
        if stopping:
            return
        stopping = True
        if child is None:
            pending_signal = signum
        else:
            child.send_signal(signum)
    for signum in (signal.SIGINT, signal.SIGTERM):
        signal.signal(signum, stop)
    next_attempt = expiry = 0
    warning = None
    trust = b""
    while not stopping:
        if child is not None and child.poll() is not None:
            return child.returncode
        now = time.time()
        try:
            current_root = Path(config['trust']).read_bytes()
            if current_root != trust:
                publish(material / 'ca.pem', current_root)
                trust, next_attempt = current_root, 0
                if child is not None and role in {'postgres', 'nats'}:
                    child.send_signal(signal.SIGHUP)
        except OSError:
            pass
        if now >= next_attempt:
            try:
                expiry = enrol(config, material, token_path.read_text().strip(), Path(config['trust']).read_bytes(), csr)
                if stopping:
                    break
                next_attempt = expiry - margin
                if child is None:
                    child_env = os.environ.copy()
                    if role == 'egress-gateway':
                        child_env.setdefault('AIDASH_SECRET_ATTACHER_HOST', config['host'])
                    if role in {'preview-gateway', 'egress-gateway', 'memory-recovery'}:
                        # These processes expose no API session or transaction issuer.
                        child_env['REINHARDT_SECRET_KEY'] = secrets.token_hex(32)
                    child = subprocess.Popen(child_args, env=child_env)
                    # A signal during Popen arrived before the handler could see the child.
                    if pending_signal is not None:
                        child.send_signal(pending_signal)
                        break
                elif role in {'postgres', 'nats'}:
                    child.send_signal(signal.SIGHUP)
            except (OSError, ValueError, http.client.HTTPException, subprocess.SubprocessError) as exc:
                LOG.warning('Workload renewal failed (%s), retry in 30s', type(exc).__name__)
                next_attempt = now + 30
        expiring = int(expiry - now <= 600)
        if expiring != warning:
            # A Prometheus textfile gauge for helpers without an application metrics endpoint.
            publish(material / 'workload_certificate.prom',
                    f'aidash_workload_certificate_expiring{{workload="{role}"}} {expiring}\n'.encode())
            if expiry and expiring:
                LOG.warning('Workload certificate has at most ten minutes left')
            warning = expiring
        time.sleep(1)
    return child.wait() if child is not None else 0


if __name__ == '__main__':
    import sys
    if sys.argv[1:2] == ['--ready']:
        ready_parser = argparse.ArgumentParser()
        ready_parser.add_argument('--ready', action='store_true')
        ready_parser.add_argument('port', nargs='?', type=int)
        ready_parser.add_argument('--leader-file', default=None)
        ready_args = ready_parser.parse_args()
        raise SystemExit(0 if ready(
            Path(os.environ.get('AIDASH_WORKLOAD_DIR', '/run/aidash/workload')),
            ready_args.port,
            ready_args.leader_file,
        ) else 1)
    parser = argparse.ArgumentParser()
    source = parser.add_mutually_exclusive_group(required=True)
    source.add_argument('--settings', type=Path)
    source.add_argument('--workload')
    parser.add_argument('--issuer')
    parser.add_argument('--cell', default='default')
    parser.add_argument('command', nargs=argparse.REMAINDER)
    args = parser.parse_args()
    command = args.command[1:] if args.command[:1] == ['--'] else args.command
    if not command:
        parser.error('missing workload command')
    if args.settings:
        config = json.loads(args.settings.read_text())
    else:
        if not args.issuer:
            parser.error('--workload requires --issuer')
        config = {'material': '/run/aidash/workload', 'trust': '/run/aidash/trust/ca.pem',
                  'token_file': '/run/aidash/enrolment/token', 'host': args.issuer,
                  'identity': {'workload': args.workload, 'cell': args.cell}}
    raise SystemExit(run(config, command))
