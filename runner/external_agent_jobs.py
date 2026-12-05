"""Durable launches of the fixed ACP executable in private Runner Pods."""
import base64
import hashlib
from ipaddress import ip_address, ip_network
import json
import os
import re
from secrets import token_urlsafe
import shutil
import subprocess
import tempfile
import threading
import time

import external_agent_files as files
from runner_journal import Rejected, identity, save, sync_directory

HARNESS = {'claude_code', 'codex', 'antigravity'}
TERMINAL = {'completed', 'failed', 'cancelled', 'uncertain'}
MAX_REQUEST = 1024 * 1024
MAX_REPLY = 8 * 1024 * 1024
MAX_HISTORY = 4 * 1024 * 1024
MAX_RECORDS = 4096
HISTORY_JOBS = {'prompt', 'recover_history'}
HISTORY_METHODS = {'session/prompt', 'session/update', 'session/request_permission',
                   'terminal/create', 'terminal/output', 'terminal/wait_for_exit',
                   'terminal/kill', 'terminal/release'}
LABEL = 'aidash-external-agent'
SCREEN_LABEL = 'aidash-external-agent-screen'
ADAPTERS = '/opt/aidash/adapters/node_modules/.bin'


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


def validate_request(request):
    if not isinstance(request, dict) or request.keys() not in ({'operation_id', 'profile_id', 'job'}, {'operation_id', 'profile_id', 'job', 'files'}):
        raise Rejected(400, 'invalid External Agent job')
    if not isinstance(request['operation_id'], str):
        raise Rejected(400, 'invalid External Agent operation id')
    operation = identity(request['operation_id'])
    profile = request['profile_id']
    job = request['job']
    if not isinstance(profile, str) or not re.fullmatch('[0-9a-f]{64}', profile):
        raise Rejected(400, 'invalid External Agent profile')
    if not isinstance(job, dict) or job.keys() != {'harness', 'timeout_seconds', 'request'}:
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
    if len(worker_input(job)) > MAX_REQUEST:
        raise Rejected(413, 'ACP job size limit')
    selected = request.get('files', [])
    if selected and call['operation'] != 'prompt':
        raise Rejected(400, 'materials require an External Agent prompt')
    files.manifest(selected)
    # The trusted server supplies a person identifier. The caller has no say in
    # the claim name or which provider profile a job can mount.
    profile_key = hashlib.sha256(canonical([profile, harness])).hexdigest()
    return operation, profile_key


class ExternalAgentJobs:
    def __init__(self, runner, profile):
        self.runner = runner
        self.root = runner.root / 'external-agent-jobs'
        self.root.mkdir(mode=0o700, exist_ok=True)
        self.image = profile['image']
        self.storage_class = profile['storage_class']
        self.screen_port = profile.get('handover_port')
        if self.screen_port is not None and (type(self.screen_port) is not int or not 1024 <= self.screen_port <= 65535):
            raise ValueError('invalid External Agent handover port')
        if not re.fullmatch(r'[^\s]+@sha256:[0-9a-f]{64}', self.image) or not self.storage_class:
            raise ValueError('External Agent image must be digest pinned and have a CSI storage class')
        address = ip_address(profile['proxy_ip'])
        port = profile['proxy_port']
        if (type(port) is not int or not 1 <= port <= 65535 or address.is_loopback
                or address.is_unspecified or address.is_multicast or address.is_link_local):
            raise ValueError('invalid External Agent proxy address')
        self.proxy = f'http://{address if address.version == 4 else f"[{address}]"}:{port}'
        self.lock = threading.RLock()
        self.active = set()
        self.profile_owners = {}
        self.profile_queue = {}
        self.pending = set()
        self.last_completed = 0
        policy = {
            'apiVersion': 'networking.k8s.io/v1', 'kind': 'NetworkPolicy',
            'metadata': {'name': 'aidash-external-agent-egress'},
            'spec': {
                'podSelector': {'matchLabels': {LABEL: 'true'}},
                'policyTypes': ['Ingress', 'Egress'], 'ingress': [],
                'egress': [{'to': [{'ipBlock': {'cidr': str(ip_network(address))}}],
                            'ports': [{'protocol': 'TCP', 'port': port}]}],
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
        return {key: record[key] for key in ('operation_id', 'status', 'reply', 'error', 'artifacts', 'artifacts_error') if key in record}

    def accept(self, request):
        operation, profile = validate_request(request)
        digest = hashlib.sha256(canonical(request)).hexdigest()
        authenticate = request['job']['request']['operation'] == 'authenticate'
        if authenticate and self.screen_port is None:
            raise Rejected(409, 'External Agent handover unavailable')
        with self.lock:
            if (self.root / (operation + '.json')).exists():
                record = self.read(operation)
                if record['digest'] is not None and record['digest'] != digest:
                    raise Rejected(409, 'External Agent job already names a different request')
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
                      'job': request['job'], 'image': self.image, 'cancel': False, 'accepted_at': time.time()}
            if selected:
                record['files'] = selected
            if authenticate:
                record.update(screen_token=token_urlsafe(32), screen_port=self.screen_port)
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
            received = files.write_chunk(path, offset, data, entry['size'])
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
                files.verify(path, entry)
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
                data = stream.read(files.CHUNK_BYTES)
            return {'data': base64.b64encode(data).decode(), 'offset': offset,
                    'size': entry['size'], 'digest': entry['digest']}

    def screen(self, operation):
        operation = identity(operation)
        with self.lock:
            record = self.read(operation)
            if record['status'] != 'dispatching' or record['cancel'] or 'screen_token' not in record:
                raise Rejected(404, 'External Agent handover screen unavailable')
        name = self.pod_name(operation)
        result = self.runner.kube(['get', 'pod', name, '--ignore-not-found', '-o', 'json'], timeout=5, check=False)
        if result.returncode or not result.stdout.strip():
            raise Rejected(404, 'External Agent handover screen unavailable')
        pod = json.loads(result.stdout)
        metadata = pod.get('metadata', {})
        raw_ip = pod.get('status', {}).get('podIP')
        if (metadata.get('annotations', {}).get('aidash/digest') != record['digest']
                or metadata.get('labels', {}).get(SCREEN_LABEL) != 'true' or not raw_ip):
            raise Rejected(404, 'External Agent handover screen unavailable')
        marker = self.runner.kube(['exec', name, '-c', 'acp', '--', '/usr/bin/test', '-f',
                                   '/tmp/acp-handover-ready'], timeout=5, check=False)
        if marker.returncode:
            raise Rejected(404, 'External Agent handover screen unavailable')
        with self.lock:
            current = self.read(operation)
            if current['status'] != 'dispatching' or current['cancel']:
                raise Rejected(404, 'External Agent handover screen unavailable')
        return {'address': str(ip_address(raw_ip)), 'port': record['screen_port'], 'token': record['screen_token']}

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
        if 'screen_token' in record:
            labels[SCREEN_LABEL] = 'true'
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
        command = ['exec', '-i', name, '-c', 'acp', '--', '/usr/bin/python3',
                   '/opt/aidash/external_agent_files.py', action]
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
        files.manifest(observed)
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
            files.verify(target, entry)
        sync_directory(directory)
        sync_directory(self.root)
        return artifacts

    def dispatch(self, record):
        operation = record['operation_id']
        name = self.pod_name(operation)
        self.ensure_profile(record['profile'])
        self.runner.kube(['create', '-f', '-'], canonical(self.manifest(record)))
        self.runner.kube(['wait', '--for=condition=Ready', 'pod/' + name, '--timeout=150s'], timeout=160)
        pod = self.runner.kube_json(['get', 'pod', name, '-o', 'json'])
        if pod['metadata'].get('annotations', {}).get('aidash/digest') != record['digest']:
            raise RuntimeError('External Agent Pod identity mismatch')
        self.stage(name, record)
        with self.lock:
            record = self.read(operation)
            if record['cancel']:
                return {'status': 'cancelled'}
            record['status'] = 'dispatching'
            self.write(record)
        command = ['exec', '-i', name, '-c', 'acp', '--']
        job = record['job']
        request = job
        if 'screen_token' in record:
            command += ['/usr/bin/python3', '/opt/aidash/account_handover.py']
            request = {'job': job, 'screen_token': record['screen_token'], 'screen_port': record['screen_port']}
        else:
            command += ['/usr/local/bin/aidash-acp', ADAPTERS, '/profile', '/work']
        timeout = job['timeout_seconds'] + 15
        if job['request']['operation'] in HISTORY_JOBS:
            path = self.history_path(operation)
            fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
            with os.fdopen(fd, 'wb') as output, tempfile.TemporaryFile() as source:
                sync_directory(self.root)
                source.write(worker_input(request))
                source.seek(0)
                try:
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
                except (KeyError, RuntimeError, ValueError, OSError, subprocess.SubprocessError):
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
                record.pop('screen_token', None)
                record.pop('outcome', None)
                self.write(record)
                self.clear_history(operation)
                self.pending.discard(operation)
                self.last_completed = max(self.last_completed, record['finished_at'])
                settled = True
        finally:
            with self.lock:
                self.active.discard(operation)
                if settled:
                    del self.profile_owners[profile]
                    self.start_next(profile)
