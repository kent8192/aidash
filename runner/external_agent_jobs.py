"""Durable launches of the fixed ACP executable in private Runner Pods."""
import base64
import hashlib
from ipaddress import ip_address, ip_network
import json
import os
import re
import shutil
import subprocess
import tempfile
import threading
import time
import unicodedata
from urllib.parse import urlsplit

from runner_journal import Rejected, identity, save, sync_directory

HARNESS = {'claude_code', 'codex', 'antigravity'}
TERMINAL = {'completed', 'failed', 'cancelled', 'uncertain'}
MAX_REQUEST = 1024 * 1024
MAX_REPLY = 8 * 1024 * 1024
MAX_HISTORY = 4 * 1024 * 1024
MAX_RECORDS = 4096
HISTORY_JOBS = {'prompt', 'recover_history'}
MAX_PERMISSIONS = 256
PERMISSION_ANSWERS = {'allow_once', 'reject_once'}
PERMISSION_FRAME = b'{"permission_request":'
HISTORY_METHODS = {'session/prompt', 'session/update', 'session/request_permission',
                   'terminal/create', 'terminal/output', 'terminal/wait_for_exit',
                   'terminal/kill', 'terminal/release'}
LABEL = 'aidash-external-agent'
ADAPTERS = '/opt/aidash/adapters/node_modules/.bin'
ACP = '/usr/local/bin/aidash-acp'
SIGN_IN = (ACP, 'account-sign-in')
CHUNK_BYTES = 4 << 20
WORK_BYTES = 1 << 30
MAX_FILES = 1024


def valid_path(path):
    if not isinstance(path, str) or '\\' in path:
        return False
    try:
        size = len(path.encode())
        return (size <= 1024 and all(p not in ('', '.', '..') and len(p.encode()) <= 255 for p in path.split('/'))
                and not any(unicodedata.category(c) == 'Cc' for c in path))
    except UnicodeError:
        return False


def validate_manifest(files):
    if not isinstance(files, list) or len(files) > MAX_FILES:
        raise Rejected(400, 'invalid External Agent file manifest')
    seen, paths, total = set(), set(), 0
    for entry in files:
        if (not isinstance(entry, dict) or entry.keys() != {'id', 'path', 'size', 'digest'}
                or not isinstance(entry['id'], str) or not valid_path(entry['path'])
                or type(entry['size']) is not int or not 0 <= entry['size'] <= WORK_BYTES
                or not isinstance(entry['digest'], str) or not re.fullmatch('[0-9a-f]{64}', entry['digest'])):
            raise Rejected(400, 'invalid External Agent file')
        file_id = identity(entry['id'])
        path = entry['path']
        if file_id in seen or path in paths:
            raise Rejected(400, 'duplicate External Agent file')
        seen.add(file_id)
        paths.add(path)
        total += entry['size']
    for path in paths:
        components = path.split('/')
        if any('/'.join(components[:depth]) in paths for depth in range(1, len(components))):
            raise Rejected(400, 'External Agent paths overlap')
    if total > WORK_BYTES:
        raise Rejected(413, 'External Agent workspace byte limit')
    return total


def write_chunk(path, offset, data, size):
    if not 0 <= offset <= size or len(data) > CHUNK_BYTES or offset + len(data) > size:
        raise Rejected(400, 'invalid External Agent chunk range')
    path.parent.mkdir(parents=True, mode=0o700, exist_ok=True)
    with os.fdopen(os.open(path, os.O_RDWR | os.O_NOFOLLOW | os.O_CREAT, 0o600), 'r+b') as stream:
        current = os.fstat(stream.fileno()).st_size
        stream.seek(offset)
        if offset < current:
            if stream.read(len(data)) != data:
                raise Rejected(409, 'FILE_CHANGED')
        elif offset == current:
            stream.write(data)
            stream.flush()
            os.fsync(stream.fileno())
        else:
            raise Rejected(409, 'missing preceding External Agent chunk')
    return offset + len(data)


def verify_file(path, entry):
    with path.open('rb') as stream:
        if os.fstat(stream.fileno()).st_size != entry['size']:
            raise Rejected(409, 'External Agent file size mismatch')
        if hashlib.file_digest(stream, 'sha256').hexdigest() != entry['digest']:
            raise Rejected(409, 'External Agent file digest mismatch')


def canonical(value):
    return json.dumps(value, separators=(',', ':'), sort_keys=True).encode()


def worker_input(value):
    return json.dumps(value, separators=(',', ':'), ensure_ascii=False).encode()


def append_history(records, record, size):
    fields = {'actor', 'source', 'sequence', 'observed_at_unix_ms', 'session_id', 'method', 'payload'}
    if (not isinstance(record, dict) or record.keys() != fields
            or record['actor'] != 'external_agent'
            or record['source'] not in ('client', 'live', 'replayed')
            or type(record['sequence']) is not int or record['sequence'] != len(records) + 1
            or not isinstance(record['session_id'], str)
            or not 0 < len(record['session_id'].encode()) <= 1024
            or not isinstance(record['payload'], dict)
            or not isinstance(record['method'], str) or record['method'] not in HISTORY_METHODS
            or len(records) == MAX_RECORDS):
        return None
    clock = record['observed_at_unix_ms']
    if clock is not None and (type(clock) is not int or not 0 <= clock < 2 ** 64):
        return None
    size += len(json.dumps(record, separators=(',', ':'), ensure_ascii=False,
                           allow_nan=False).encode()) + 1
    if size > MAX_HISTORY:
        return None
    records.append(record)
    return size


def read_history_stream(stream):
    """Read the complete record prefix and the final receipt, if one arrived."""
    records, size = [], len(b'{"records":[]}')
    for _ in range(MAX_RECORDS + 1):
        line = stream.readline(MAX_REPLY + 1)
        if not line or len(line) > MAX_REPLY:
            break
        if line.startswith(PERMISSION_FRAME):
            # A permission request belongs to the relay, not to the history.
            continue
        try:
            frame = json.loads(line)
            if isinstance(frame, dict) and isinstance(frame.get('status'), str):
                if not stream.read(1):
                    return records, frame
                break
            if not line.endswith(b'\n'):
                break
            next_size = append_history(records, frame, size)
            if next_size is None:
                break
            size = next_size
        except (ValueError, RecursionError):
            break
    return records, None


HEADER_NAME_RE = re.compile(r"^[!#$%&'*+\-.^_`|~0-9A-Za-z]{1,128}$")


def _has_control_or_whitespace(value):
    return any(ord(ch) <= 0x20 or ord(ch) == 0x7f for ch in value)


def _has_control(value):
    return any(ord(ch) <= 0x1f or ord(ch) == 0x7f for ch in value)


def _validate_http_url(url, *, allow_path=True):
    if not isinstance(url, str) or not 0 < len(url) <= 2048 or _has_control_or_whitespace(url):
        return None
    parsed = urlsplit(url)
    if (parsed.scheme not in ('http', 'https')
            or parsed.username is not None
            or parsed.password is not None
            or not parsed.hostname
            or parsed.fragment):
        return None
    try:
        port = parsed.port
    except ValueError:
        return None
    if port is not None and not 1 <= port <= 65535:
        return None
    if not allow_path and (parsed.path not in ('', '/') or parsed.query):
        return None
    return parsed


def _validate_endpoint(ip_value, port_value, label):
    address = ip_address(ip_value)
    if (type(port_value) is not int or not 1 <= port_value <= 65535 or address.is_loopback
            or address.is_unspecified or address.is_multicast or address.is_link_local):
        raise ValueError(f'invalid External Agent {label} address')
    return address, port_value


def _validate_gateway(gateway, gateway_origin=None):
    if not isinstance(gateway, dict) or gateway.keys() != {'base_url', 'headers'}:
        raise Rejected(400, 'invalid External Agent gateway')
    base_url = gateway['base_url']
    if _validate_http_url(base_url) is None:
        raise Rejected(400, 'invalid External Agent gateway base_url')
    if gateway_origin:
        origins = [gateway_origin] if isinstance(gateway_origin, str) else list(gateway_origin)
        if origins and not any(base_url.startswith(origin.rstrip('/') + '/') for origin in origins):
            raise Rejected(400, 'External Agent gateway base_url outside configured origin')
    headers = gateway['headers']
    if not isinstance(headers, dict) or not 1 <= len(headers) <= 8:
        raise Rejected(400, 'invalid External Agent gateway headers')
    for name, value in headers.items():
        if (not isinstance(name, str) or not HEADER_NAME_RE.fullmatch(name)
                or not isinstance(value, str) or len(value) > 4096 or _has_control(value)):
            raise Rejected(400, 'invalid External Agent gateway header entry')


def validate_request(request, gateway_origin=None):
    if not isinstance(request, dict) or request.keys() not in ({'operation_id', 'profile_id', 'job'}, {'operation_id', 'profile_id', 'job', 'files'}):
        raise Rejected(400, 'invalid External Agent job')
    if not isinstance(request['operation_id'], str):
        raise Rejected(400, 'invalid External Agent operation id')
    operation = identity(request['operation_id'])
    profile = request['profile_id']
    job = request['job']
    if not isinstance(profile, str) or not re.fullmatch('[0-9a-f]{64}', profile):
        raise Rejected(400, 'invalid External Agent profile')
    base_keys = {'harness', 'timeout_seconds', 'request'}
    optional_keys = {'gateway', 'permission_wait_seconds'}
    if not isinstance(job, dict) or not base_keys <= job.keys() <= base_keys | optional_keys:
        raise Rejected(400, 'invalid ACP job')
    harness, seconds, call = job['harness'], job['timeout_seconds'], job['request']
    if not isinstance(harness, str) or harness not in HARNESS or type(seconds) is not int or not 1 <= seconds <= 3600:
        raise Rejected(400, 'invalid ACP job settings')
    if not isinstance(call, dict) or not isinstance(call.get('operation'), str):
        raise Rejected(400, 'invalid ACP request')
    fields = {
        'inspect_authentication': {'operation'},
        'authenticate': {'operation'},
        'prompt': {'operation', 'text', 'model', 'session'},
        'recover_history': {'operation', 'session'},
    }.get(call['operation'])
    if fields is None or not call.keys() <= fields:
        raise Rejected(400, 'invalid External Agent operation')
    if (call['operation'] == 'prompt' and not isinstance(call.get('text'), str)
            or call['operation'] == 'recover_history' and not isinstance(call.get('session'), str)
            or any(call.get(field) is not None and not isinstance(call[field], str) for field in ('model', 'session'))):
        raise Rejected(400, 'invalid ACP operation parameters')
    if 'permission_wait_seconds' in job:
        wait = job['permission_wait_seconds']
        if call['operation'] != 'prompt' or type(wait) is not int or not 1 <= wait <= 3600:
            raise Rejected(400, 'invalid External Agent permission wait')
    if 'gateway' in job:
        if harness != 'claude_code' or call['operation'] not in ('prompt', 'recover_history'):
            raise Rejected(400, 'gateway is only supported for Claude Code prompt and history jobs')
        _validate_gateway(job['gateway'], gateway_origin=gateway_origin)
    try:
        size = len(worker_input(job))
    except UnicodeEncodeError:
        # A lone surrogate decodes from JSON but cannot reach the worker as UTF-8.
        raise Rejected(400, 'ACP job text must be valid Unicode') from None
    if size > MAX_REQUEST:
        raise Rejected(413, 'ACP job size limit')
    selected = request.get('files', [])
    if selected and call['operation'] != 'prompt':
        raise Rejected(400, 'materials require an External Agent prompt')
    validate_manifest(selected)
    # The trusted server supplies a person identifier. The caller has no say in
    # the claim name or which provider profile a job can mount.
    profile_key = hashlib.sha256(canonical([profile, harness])).hexdigest()
    return operation, profile_key


class PermissionRelay:
    """Carry one job's permission requests from the helper to its record."""

    def __init__(self, jobs, operation):
        self.jobs = jobs
        self.operation = operation

    @staticmethod
    def frame(line):
        """The permission request a stdout line carries, or None for any other line."""
        if not line.startswith(PERMISSION_FRAME):
            return None
        try:
            frame = json.loads(line)['permission_request']
        except (ValueError, KeyError, RecursionError):
            return None
        if (not isinstance(frame, dict) or not isinstance(frame.get('id'), str)
                or not re.fullmatch(r'[0-9A-Za-z_-]{1,64}', frame['id'])):
            return None
        kind, title, locations = frame.get('kind'), frame.get('title'), frame.get('locations', [])
        wait = frame.get('wait_seconds')
        if (kind is not None and not (isinstance(kind, str) and len(kind) <= 64)
                or title is not None and not (isinstance(title, str) and len(title) <= 1024)
                or not isinstance(locations, list) or len(locations) > 16
                or not all(isinstance(path, str) and len(path) <= 4096 for path in locations)
                or type(wait) is not int or not 0 <= wait <= 3600):
            return None
        return {'id': frame['id'], 'kind': kind, 'title': title, 'locations': locations, 'wait_seconds': wait}

    def opened(self, send):
        with self.jobs.lock:
            self.jobs.permission_senders[self.operation] = send

    def request(self, frame):
        with self.jobs.lock:
            record = self.jobs.read(self.operation)
            entries = record.setdefault('permissions', [])
            if len(entries) >= MAX_PERMISSIONS or any(entry['id'] == frame['id'] for entry in entries):
                return
            entries.append({**frame, 'state': 'pending', 'raised_at': time.time()})
            self.jobs.write(record)

    def closed(self):
        with self.jobs.lock:
            self.jobs.permission_senders.pop(self.operation, None)
            try:
                record = self.jobs.read(self.operation)
            except Rejected:
                return
            waiting = [entry for entry in record.get('permissions', []) if entry['state'] == 'pending']
            for entry in waiting:
                # The helper has ended: it rejected whatever was still unanswered.
                entry['state'] = 'closed'
            if waiting:
                self.jobs.write(record)


def require_acp_capabilities(probe):
    if probe.returncode == 0:
        manifest = json.loads(probe.stdout)
        if isinstance(manifest, dict):
            caps = manifest.get('capabilities')
            version = manifest.get('protocol_version')
            if (isinstance(version, str) and re.fullmatch(r'1(?:\.(?:0|[1-9][0-9]*)){2}', version)
                    and all(int(n) <= 0xffffffff for n in version.split('.'))
                    and isinstance(caps, list) and all(isinstance(c, str) for c in caps)
                    and {'account_sign_in', 'job_files', 'acp_process'}.issubset(caps)):
                return
    raise RuntimeError('Incompatible ACP job image')


class ExternalAgentJobs:
    def __init__(self, runner, profile):
        self.runner = runner
        self.root = runner.root / 'external-agent-jobs'
        self.root.mkdir(mode=0o700, exist_ok=True)
        self.image = profile['image']
        self.storage_class = profile['storage_class']
        if not re.fullmatch(r'[^\s]+@sha256:[0-9a-f]{64}', self.image) or not self.storage_class:
            raise ValueError('External Agent image must be digest pinned and have a CSI storage class')
        address, port = _validate_endpoint(profile['proxy_ip'], profile['proxy_port'], 'proxy')
        self.proxy = f'http://{address if address.version == 4 else f"[{address}]"}:{port}'
        gateway_endpoints = []
        gateway_origins = []
        if profile.get('gateway_ip') is not None or profile.get('gateway_port') is not None:
            gateway_endpoints.append(_validate_endpoint(profile.get('gateway_ip'), profile.get('gateway_port'), 'gateway'))
        gateway_origin = profile.get('gateway_origin')
        if gateway_origin is not None:
            if _validate_http_url(gateway_origin, allow_path=False) is None:
                raise ValueError('invalid External Agent gateway origin')
            gateway_origins.append(gateway_origin.rstrip('/'))
        extra_gateways = profile.get('extra_gateways') or []
        if not isinstance(extra_gateways, list):
            raise ValueError('invalid External Agent extra_gateways')
        for entry in extra_gateways:
            if not isinstance(entry, dict) or entry.keys() != {'ip', 'port', 'origin'}:
                raise ValueError('invalid External Agent extra gateway entry')
            gateway_endpoints.append(_validate_endpoint(entry['ip'], entry['port'], 'gateway'))
            if _validate_http_url(entry['origin'], allow_path=False) is None:
                raise ValueError('invalid External Agent gateway origin')
            gateway_origins.append(entry['origin'].rstrip('/'))
        self.gateway_origins = tuple(dict.fromkeys(gateway_origins))
        self.lock = threading.RLock()
        self.active = set()
        self.profile_owners = {}
        self.profile_queue = {}
        self.pending = set()
        self.transient_gateways = {}
        self.permission_senders = {}
        self.last_completed = 0
        egress_rules = [{'to': [{'ipBlock': {'cidr': str(ip_network(address))}}],
                         'ports': [{'protocol': 'TCP', 'port': port}]}]
        for gw_address, gw_port in dict.fromkeys(gateway_endpoints):
            egress_rules.append({'to': [{'ipBlock': {'cidr': str(ip_network(gw_address))}}],
                                 'ports': [{'protocol': 'TCP', 'port': gw_port}]})
        policy = {
            'apiVersion': 'networking.k8s.io/v1', 'kind': 'NetworkPolicy',
            'metadata': {'name': 'aidash-external-agent-egress'},
            'spec': {
                'podSelector': {'matchLabels': {LABEL: 'true'}},
                'policyTypes': ['Ingress', 'Egress'], 'ingress': [],
                'egress': egress_rules,
            },
        }
        runner.kube(['apply', '-f', '-'], canonical(policy))
        records = [self.read(path.stem) for path in self.root.glob('*.json')]
        # Retire surviving Pod writers before allowing accepted work to take their profile.
        records.sort(key=lambda record: (record['status'] == 'accepted',
                                         record.get('accepted_at', 0), record['operation_id']))
        with self.lock:
            for record in records:
                if record['status'] not in TERMINAL:
                    self.pending.add(record['operation_id'])
                    if record['status'] != 'awaiting_files':
                        self.start(record)
                elif record.get('finished_at'):
                    self.clear_history(record['operation_id'])
                    self.last_completed = max(self.last_completed, record['finished_at'])

    def read(self, operation):
        try:
            return json.loads((self.root / (operation + '.json')).read_bytes())
        except FileNotFoundError:
            raise Rejected(404, 'External Agent job unavailable') from None

    def write(self, record):
        save(self.root / (record['operation_id'] + '.json'), record)

    @staticmethod
    def public(record):
        view = {key: record[key] for key in ('operation_id', 'status', 'reply', 'error', 'artifacts', 'artifacts_error') if key in record}
        # Only the requests still waiting for the server's answer.
        pending = [entry for entry in record.get('permissions', []) if entry['state'] == 'pending']
        if pending and record['status'] not in TERMINAL:
            view['permissions'] = pending
        return view

    def accept(self, request):
        operation, profile = validate_request(request, gateway_origin=self.gateway_origins)
        gateway = request['job'].get('gateway')
        sanitized_job = {key: value for key, value in request['job'].items() if key != 'gateway'}
        digest_payload = {**request, 'job': sanitized_job, 'requires_gateway': gateway is not None}
        digest = hashlib.sha256(canonical(digest_payload)).hexdigest()
        with self.lock:
            if (self.root / (operation + '.json')).exists():
                record = self.read(operation)
                if record['digest'] is not None and record['digest'] != digest:
                    raise Rejected(409, 'External Agent job already names a different request')
                if gateway is not None and record['status'] in ('accepted', 'awaiting_files'):
                    self.transient_gateways.setdefault(operation, gateway)
                if record['status'] not in TERMINAL and record['status'] != 'awaiting_files':
                    self.start(record)
                return self.public(record)
            if not self.runner.proven:
                raise Rejected(503, 'Runner isolation is not proven')
            selected = request.get('files', [])
            if selected:
                self.runner.require_disk(sum(entry['size'] for entry in selected))
            record = {'operation_id': operation, 'profile': profile, 'digest': digest,
                      'status': 'awaiting_files' if selected else 'accepted',
                      'job': sanitized_job, 'image': self.image, 'cancel': False, 'accepted_at': time.time()}
            if gateway is not None:
                record['requires_gateway'] = True
                self.transient_gateways[operation] = gateway
            if selected:
                record['files'] = selected
            self.write(record)
            self.pending.add(operation)
            if not selected:
                self.start(record)
            return self.public(record)

    def status(self, operation):
        operation = identity(operation)
        with self.lock:
            record = self.read(operation)
            if (record['status'] not in TERMINAL
                    and self.profile_owners.get(record['profile']) == operation
                    and operation not in self.active):
                self.start(record)
            return self.public(record)

    def history_path(self, operation):
        return self.root / (identity(operation) + '.acp-history')

    def clear_history(self, operation):
        try:
            self.history_path(operation).unlink(missing_ok=True)
        except OSError:
            # The terminal job remains authoritative and startup can retry cleanup.
            pass

    def partial_history(self, record):
        call = record['job']['request']
        if call['operation'] not in HISTORY_JOBS:
            return None
        try:
            with self.history_path(record['operation_id']).open('rb') as stream:
                records, final = read_history_stream(stream)
            if not records and final is not None and isinstance(final.get('records'), list):
                size = len(b'{"records":[]}')
                for event in final['records']:
                    size = append_history(records, event, size)
                    if size is None:
                        break
        except (OSError, ValueError, RecursionError):
            return None
        if not records:
            return None
        queued = next((event for event in records
                       if event['source'] == 'client' and event['method'] == 'session/prompt'
                       and event['payload'].get('phase') == 'queued'), None)
        return {'status': 'failed', 'reason': 'disconnected',
                'session': queued['session_id'] if queued else call.get('session'),
                'prompt_queued': queued is not None, 'records': records, 'history_truncated': True}

    def file_dir(self, operation, direction):
        return self.root / (operation + '.' + direction)

    def input_chunk(self, operation, file_id, offset, data):
        operation = identity(operation)
        with self.lock:
            record = self.read(operation)
            if record['status'] != 'awaiting_files':
                raise Rejected(409, 'External Agent input staging is closed')
            entry = next((item for item in record['files'] if item['id'] == identity(file_id)), None)
            if entry is None:
                raise Rejected(404, 'External Agent input unavailable')
            path = self.file_dir(operation, 'inputs') / file_id
            existed = path.exists()
            if data and (not existed or offset >= path.stat().st_size):
                self.runner.require_disk(len(data))
            received = write_chunk(path, offset, data, entry['size'])
            if not existed:
                sync_directory(path.parent)
                sync_directory(self.root)
            return {'received': received}

    def commit_inputs(self, operation):
        operation = identity(operation)
        with self.lock:
            record = self.read(operation)
            if record['status'] != 'awaiting_files':
                return self.public(record)
            if not self.runner.proven:
                raise Rejected(503, 'Runner isolation is not proven')
            for entry in record['files']:
                path = self.file_dir(operation, 'inputs') / entry['id']
                if not path.is_file():
                    raise Rejected(409, 'External Agent input is incomplete')
                verify_file(path, entry)
            record.update(status='accepted', accepted_at=time.time())
            self.write(record)
            self.start(record)
            return self.public(record)

    def output_chunk(self, operation, file_id, offset):
        operation, file_id = identity(operation), identity(file_id)
        with self.lock:
            record = self.read(operation)
            entry = next((item for item in record.get('artifacts', []) if item['id'] == file_id), None)
            if record['status'] != 'completed' or entry is None:
                raise Rejected(404, 'External Agent artifact unavailable')
            if not 0 <= offset <= entry['size']:
                raise Rejected(400, 'invalid External Agent artifact offset')
            with (self.file_dir(operation, 'artifacts') / file_id).open('rb') as stream:
                stream.seek(offset)
                data = stream.read(CHUNK_BYTES)
            return {'data': base64.b64encode(data).decode(), 'offset': offset,
                    'size': entry['size'], 'digest': entry['digest']}

    def _active_auth_pod(self, operation):
        operation = identity(operation)
        with self.lock:
            record = self.read(operation)
            job = record.get('job') or {}
            if (record['status'] != 'dispatching' or record['cancel']
                    or job.get('request', {}).get('operation') != 'authenticate'):
                raise Rejected(404, 'External Agent sign-in unavailable')
        name = self.pod_name(operation)
        result = self.runner.kube(['get', 'pod', name, '--ignore-not-found', '-o', 'json'], timeout=5, check=False)
        if result.returncode or not result.stdout.strip():
            raise Rejected(404, 'External Agent sign-in unavailable')
        pod = json.loads(result.stdout)
        metadata = pod.get('metadata', {})
        if metadata.get('annotations', {}).get('aidash/digest') != record['digest']:
            raise Rejected(404, 'External Agent sign-in unavailable')
        return operation, name

    def auth_challenge(self, operation):
        operation, name = self._active_auth_pod(operation)
        probe = self.runner.kube(
            ['exec', name, '-c', 'acp', '--', *SIGN_IN, '--read-challenge'],
            timeout=5, check=False,
        )
        if probe.returncode == 2:
            raise Rejected(409, 'External Agent sign-in callback already delivered')
        if probe.returncode != 0 or not probe.stdout.strip():
            raise Rejected(404, 'External Agent sign-in challenge unavailable')
        with self.lock:
            current = self.read(operation)
            if current['status'] != 'dispatching' or current['cancel']:
                raise Rejected(404, 'External Agent sign-in unavailable')
        try:
            challenge = json.loads(probe.stdout)
        except ValueError:
            raise Rejected(502, 'Invalid External Agent sign-in challenge') from None
        return challenge

    def deliver_auth_callback(self, operation, callback_url):
        if not isinstance(callback_url, str) or not 0 < len(callback_url) <= 8192:
            raise Rejected(400, 'invalid External Agent callback URL')
        _, name = self._active_auth_pod(operation)
        result = self.runner.kube(
            ['exec', '-i', name, '-c', 'acp', '--', *SIGN_IN, '--deliver-callback'],
            canonical({'callback_url': callback_url}), timeout=15, check=False,
        )
        if result.returncode == 1:
            raise Rejected(404, 'External Agent sign-in challenge unavailable')
        if result.returncode == 2:
            raise Rejected(409, 'External Agent sign-in callback already delivered')
        if result.returncode == 3:
            raise Rejected(400, 'invalid External Agent callback URL')
        if result.returncode != 0:
            raise Rejected(502, 'External Agent callback delivery failed')
        return {'delivered': True}

    def cancel(self, operation):
        with self.lock:
            operation = identity(operation)
            if not (self.root / (operation + '.json')).exists():
                # Fence a delayed submission before reporting that it never ran.
                record = {'operation_id': operation, 'digest': None, 'status': 'cancelled',
                          'cancel': True, 'finished_at': time.time()}
                self.write(record)
                return self.public(record)
            record = self.read(operation)
            if (record['status'] == 'awaiting_files'
                    or record['status'] == 'accepted' and self.profile_owners.get(record['profile']) != operation):
                self.remove_queued(record['profile'], operation)
                self.transient_gateways.pop(operation, None)
                record.update(status='cancelled', cancel=True, finished_at=time.time())
                record.pop('job', None)
                record.pop('screen_token', None)
                self.write(record)
                self.pending.discard(operation)
                self.last_completed = max(self.last_completed, record['finished_at'])
            if record['status'] not in TERMINAL:
                already_cancelled = record['cancel']
                record['cancel'] = True
                self.write(record)
                if record['status'] == 'dispatching' and not already_cancelled:
                    threading.Thread(target=self.stop_dispatched, args=(record,), daemon=True).start()
            return self.public(record)

    def answer_permission(self, operation, request, answer):
        """Write the server's answer to a request the harness is waiting on."""
        operation = identity(operation)
        if answer not in PERMISSION_ANSWERS:
            raise Rejected(400, 'invalid External Agent permission answer')
        with self.lock:
            record = self.read(operation)
            entry = next((item for item in record.get('permissions', []) if item['id'] == request), None)
            if entry is None or entry['state'] != 'pending':
                raise Rejected(409, 'External Agent permission request is not waiting')
            send = self.permission_senders.get(operation)
            if send is None:
                entry['state'] = 'closed'
                self.write(record)
                raise Rejected(409, 'External Agent permission request is not waiting')
            try:
                send(canonical({'permission_answer': {'id': request, 'answer': answer}}))
            except OSError:
                entry['state'] = 'closed'
                self.write(record)
                raise Rejected(409, 'External Agent permission request is not waiting') from None
            entry.update(state='answered', answer=answer)
            self.write(record)
            return self.public(record)

    def permission_relay(self, operation):
        return PermissionRelay(self, operation)

    def stop_dispatched(self, record):
        try:
            self.retire(record)
        except (KeyError, RuntimeError, ValueError, OSError, subprocess.SubprocessError):
            # Execution still has its job deadline and its own retirement path.
            pass

    def acknowledge(self, operation):
        with self.lock:
            record = self.read(identity(operation))
            if record['status'] not in TERMINAL:
                raise Rejected(409, 'External Agent job is still active')
            for field in ('reply', 'files', 'artifacts'):
                record.pop(field, None)
            self.write(record)
            self.clear_history(operation)
            for direction in ('inputs', 'artifacts'):
                directory = self.file_dir(record['operation_id'], direction)
                if directory.exists():
                    shutil.rmtree(directory)
            return {'acknowledged': True}

    def activity(self):
        with self.lock:
            return len(self.pending), self.last_completed

    @staticmethod
    def pod_name(operation):
        return 'acp-job-' + operation

    @staticmethod
    def claim_name(profile):
        return 'acp-profile-' + profile[:48]

    def manifest(self, record):
        name = self.pod_name(record['operation_id'])
        claim = self.claim_name(record['profile'])
        deadline = record['job']['timeout_seconds'] + 180
        mounts = {'profile': '/profile', 'work': '/work', 'temp': '/tmp'}
        labels = {'aidash-sandbox': 'true', LABEL: 'true'}
        env = [{'name': 'AIDASH_ACP_HTTPS_PROXY', 'value': self.proxy}]
        if record['job']['request']['operation'] in HISTORY_JOBS:
            env.append({'name': 'AIDASH_ACP_STREAM_HISTORY', 'value': '1'})
        return {
            'apiVersion': 'v1', 'kind': 'Pod',
            'metadata': {'name': name, 'labels': labels,
                         'annotations': {'aidash/digest': record['digest']}},
            'spec': {
                'runtimeClassName': self.runner.config['runtime_class'], 'restartPolicy': 'Never',
                'activeDeadlineSeconds': deadline, 'terminationGracePeriodSeconds': 5,
                'automountServiceAccountToken': False, 'enableServiceLinks': False,
                'shareProcessNamespace': False, 'hostNetwork': False, 'hostPID': False, 'hostIPC': False,
                'dnsPolicy': 'None', 'dnsConfig': {'nameservers': ['127.0.0.1']},
                'nodeSelector': self.runner.config.get('node_selector', {}),
                'tolerations': self.runner.config.get('tolerations', []),
                'securityContext': {'fsGroup': 10000, 'fsGroupChangePolicy': 'OnRootMismatch'},
                'containers': [{
                    'name': 'acp', 'image': record['image'], 'imagePullPolicy': 'IfNotPresent',
                    # The controller execs the fixed binary only after journaling dispatch.
                    'command': ['/bin/sleep', str(deadline)],
                    'env': env,
                    'securityContext': {'runAsNonRoot': True, 'runAsUser': 10000, 'runAsGroup': 10000,
                                        'allowPrivilegeEscalation': False, 'readOnlyRootFilesystem': True,
                                        'capabilities': {'drop': ['ALL']}, 'seccompProfile': {'type': 'RuntimeDefault'}},
                    'resources': {'requests': {'cpu': '250m', 'memory': '256Mi'},
                                  'limits': {'cpu': '2', 'memory': '2Gi', 'ephemeral-storage': '2Gi'}},
                    'volumeMounts': [{'name': volume, 'mountPath': path} for volume, path in mounts.items()],
                }],
                'volumes': [{'name': 'profile', 'persistentVolumeClaim': {'claimName': claim}},
                            {'name': 'work', 'emptyDir': {'sizeLimit': '1Gi'}},
                            {'name': 'temp', 'emptyDir': {'sizeLimit': '256Mi'}}],
            },
        }

    def ensure_profile(self, key):
        name = self.claim_name(key)
        spec = {'accessModes': ['ReadWriteOncePod'], 'storageClassName': self.storage_class,
                'resources': {'requests': {'storage': '1Gi'}}}
        manifest = {'apiVersion': 'v1', 'kind': 'PersistentVolumeClaim',
                    'metadata': {'name': name, 'labels': {LABEL: 'true'},
                                 'annotations': {'aidash/profile': key}}, 'spec': spec}
        # create may race another job of the same person. Compare observed
        # ownership and access mode before accepting either creation result.
        self.runner.kube(['create', '-f', '-'], canonical(manifest), check=False)
        observed = self.runner.kube_json(['get', 'persistentvolumeclaim', name, '-o', 'json'])
        if (observed['metadata'].get('annotations', {}).get('aidash/profile') != key
                or observed['spec'].get('accessModes') != spec['accessModes']
                or observed['spec'].get('storageClassName') != self.storage_class):
            raise RuntimeError('External Agent profile identity mismatch')

    def start(self, record):
        profile, operation = record['profile'], record['operation_id']
        if self.profile_owners.get(profile) == operation:
            if operation not in self.active:
                self.launch(profile, operation)
        else:
            self.profile_queue.setdefault(profile, {}).setdefault(operation, None)
            self.start_next(profile)

    def remove_queued(self, profile, operation):
        queue = self.profile_queue.get(profile)
        if queue is not None:
            queue.pop(operation, None)
            if not queue:
                del self.profile_queue[profile]

    def start_next(self, profile):
        if profile in self.profile_owners or profile not in self.profile_queue:
            return
        operation = next(iter(self.profile_queue[profile]))
        self.remove_queued(profile, operation)
        self.profile_owners[profile] = operation
        self.launch(profile, operation)

    def launch(self, profile, operation):
        self.active.add(operation)
        threading.Thread(target=self.run, args=(profile, operation), daemon=True).start()

    @staticmethod
    def file_helper(name, action, entry=None):
        command = ['exec', '-i', name, '-c', 'acp', '--', ACP, 'files', action]
        if entry is not None:
            command.extend((entry['path'], str(entry['size']), entry['digest']))
        return command

    def stage(self, name, record):
        for entry in record.get('files', []):
            source = self.file_dir(record['operation_id'], 'inputs') / entry['id']
            with source.open('rb') as stream:
                self.runner.kube_file(self.file_helper(name, 'stage', entry), source=stream, timeout=90)

    def collect(self, name, record):
        result = self.runner.kube(self.file_helper(name, 'manifest'))
        if len(result.stdout) > 2 * MAX_REQUEST:
            raise Rejected(413, 'External Agent artifact manifest size limit')
        observed = json.loads(result.stdout)
        validate_manifest(observed)
        inputs = {entry['path']: entry['digest'] for entry in record.get('files', [])}
        artifacts = [entry for entry in observed if inputs.get(entry['path']) != entry['digest']]
        if not artifacts:
            return []
        self.runner.require_disk(sum(entry['size'] for entry in artifacts))
        directory = self.file_dir(record['operation_id'], 'artifacts')
        directory.mkdir(mode=0o700, exist_ok=True)
        for entry in artifacts:
            target = directory / entry['id']
            with target.open('wb') as stream:
                self.runner.kube_file(self.file_helper(name, 'fetch', entry), destination=stream, timeout=90)
                stream.flush()
                os.fsync(stream.fileno())
            verify_file(target, entry)
        sync_directory(directory)
        sync_directory(self.root)
        return artifacts

    def dispatch(self, record):
        operation = record['operation_id']
        with self.lock:
            gateway = self.transient_gateways.get(operation)
        if record.get('requires_gateway') and gateway is None:
            return {'status': 'failed', 'error': 'External Agent gateway credentials unavailable'}
        name = self.pod_name(operation)
        self.ensure_profile(record['profile'])
        self.runner.kube(['create', '-f', '-'], canonical(self.manifest(record)))
        self.runner.kube(['wait', '--for=condition=Ready', 'pod/' + name, '--timeout=150s'], timeout=160)
        pod = self.runner.kube_json(['get', 'pod', name, '-o', 'json'])
        if pod['metadata'].get('annotations', {}).get('aidash/digest') != record['digest']:
            raise RuntimeError('External Agent Pod identity mismatch')
        # Negotiate with this Pod, including queued jobs pinned before a rollback.
        require_acp_capabilities(self.runner.kube(
            ['exec', name, '-c', 'acp', '--', ACP, '--capabilities'], timeout=5, check=False))
        self.stage(name, record)
        with self.lock:
            record = self.read(operation)
            if record['cancel']:
                return {'status': 'cancelled'}
            record['status'] = 'dispatching'
            self.write(record)
        command = ['exec', '-i', name, '-c', 'acp', '--']
        job = dict(record['job'])
        if gateway is not None:
            job['gateway'] = gateway
        request = job
        if job['request']['operation'] == 'authenticate':
            command += SIGN_IN
            request = {'job': job}
        else:
            command += [ACP, ADAPTERS, '/profile', '/work']
        timeout = job['timeout_seconds'] + 15
        if job['request']['operation'] in HISTORY_JOBS:
            path = self.history_path(operation)
            fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
            with os.fdopen(fd, 'wb') as output:
                sync_directory(self.root)
                try:
                    if job['request']['operation'] == 'prompt':
                        # Stdin stays open: the harness may ask permission, and
                        # the server's answer is written to it.
                        self.runner.kube_stream(command, worker_input(request), output,
                                                self.permission_relay(operation), timeout=timeout)
                    else:
                        with tempfile.TemporaryFile() as source:
                            source.write(worker_input(request))
                            source.seek(0)
                            self.runner.kube_file(command, source=source, destination=output, timeout=timeout)
                finally:
                    os.fsync(output.fileno())
            with path.open('rb') as stream:
                _, reply = read_history_stream(stream)
        else:
            result = self.runner.kube(command, worker_input(request), timeout=timeout, check=False)
            reply = json.loads(result.stdout) if not result.returncode and len(result.stdout) <= MAX_REPLY else None
        if not isinstance(reply, dict) or not isinstance(reply.get('status'), str):
            return {'status': 'uncertain', 'error': 'ACP worker exit or reply could not be confirmed'}
        outcome = {'status': 'completed', 'reply': reply}
        if reply['status'] == 'stopped' and reply.get('reason') != 'cancelled':
            try:
                artifacts = self.collect(name, record)
                if artifacts:
                    outcome['artifacts'] = artifacts
            except (KeyError, ValueError, OSError, RuntimeError, Rejected, subprocess.SubprocessError):
                outcome['artifacts_error'] = 'External Agent artifact collection failed'
        return outcome

    def retire(self, record):
        name = self.pod_name(record['operation_id'])
        current = self.runner.kube(['get', 'pod', name, '--ignore-not-found', '-o', 'json'], check=False)
        if current.returncode:
            return False
        if not current.stdout.strip():
            return True
        pod = json.loads(current.stdout)
        if pod['metadata'].get('annotations', {}).get('aidash/digest') != record['digest']:
            return False
        deleted = self.runner.kube(['delete', 'pod', name, '--ignore-not-found', '--wait=true', '--timeout=20s'],
                                   timeout=25, check=False)
        return not deleted.returncode

    def run(self, profile, operation):
        settled = False
        try:
            with self.lock:
                record = self.read(operation)
                previous = record['status']
                if previous == 'accepted' and not record['cancel'] and self.runner.proven:
                    record['status'] = 'starting'
                    self.write(record)
            if previous != 'accepted':
                # Only the dispatching state may have sent a prompt. Observe
                # and retire a previously created Pod without rerunning it.
                status = 'failed' if previous == 'starting' else 'uncertain'
                outcome = record.get('outcome', {'status': status, 'error': 'ACP job interrupted before settlement'})
            elif record['cancel']:
                outcome = {'status': 'cancelled'}
            elif record['status'] == 'starting':
                try:
                    outcome = self.dispatch(record)
                except (KeyError, RuntimeError, ValueError, OSError, Rejected, subprocess.SubprocessError):
                    dispatched = self.read(operation)['status'] == 'dispatching'
                    outcome = {'status': 'uncertain' if dispatched else 'failed',
                               'error': 'ACP dispatch interrupted' if dispatched else 'ACP sandbox unavailable'}
            else:
                outcome = {'status': 'failed', 'error': 'Runner isolation is not proven'}
            with self.lock:
                record = self.read(operation)
                record.update(status='retiring', outcome=outcome)
                self.write(record)
            # A failed deletion stays busy. The Pod deadline also stops the
            # sandbox when the controller is down before retirement succeeds.
            while True:
                try:
                    if self.retire(record):
                        break
                except (KeyError, RuntimeError, ValueError, OSError, subprocess.SubprocessError):
                    pass
                time.sleep(5)
            with self.lock:
                record = self.read(operation)
                if outcome['status'] == 'uncertain':
                    # On restart or cancellation, adopt the surviving complete
                    # records after retiring the original Pod without redispatch.
                    partial = self.partial_history(record)
                    if partial is not None:
                        outcome['reply'] = partial
                record.update(outcome, finished_at=time.time())
                record.pop('job', None)
                record.pop('outcome', None)
                record.pop('permissions', None)
                self.write(record)
                self.clear_history(operation)
                self.pending.discard(operation)
                self.last_completed = max(self.last_completed, record['finished_at'])
                settled = True
        finally:
            with self.lock:
                self.transient_gateways.pop(operation, None)
                self.active.discard(operation)
                if settled:
                    del self.profile_owners[profile]
                    self.start_next(profile)
