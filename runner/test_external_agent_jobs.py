"""Exercise the authenticated Runner endpoint and its Kubernetes boundary."""
from http.client import HTTPConnection
from http.server import ThreadingHTTPServer
from pathlib import Path
from threading import Event, Thread
from types import SimpleNamespace
from uuid import uuid4
import base64
import hashlib
import json
import subprocess
import time

import pytest

from handler_fixture import Handler
import external_agent_files
from external_agent_jobs import ExternalAgentJobs
from runner_journal import save

PROFILE = {'image': 'worker.test/acp@sha256:' + 'a' * 64, 'storage_class': 'csi-rwop',
           'proxy_ip': '192.0.2.20', 'proxy_port': 3128}


class Kubernetes:
    token = 't' * 32
    proven = True
    config = {'runtime_class': 'runsc'}

    def __init__(self, root):
        self.root = root
        self.pods = {}
        self.claims = {}
        self.policies = []
        self.executions = []
        self.pod_events = []
        self.running = Event()
        self.stopped = Event()
        self.pause = False
        self.paused_ops = set()
        self.op_running = {}
        self.op_release = {}
        self.snapshot_started = Event()
        self.snapshot_release = Event()
        self.snapshot_release.set()
        self.wait_snapshot_gate = False
        self.permission_frames = []
        self.permission_answers = []
        self.answer_received = Event()
        self.raised = Event()
        self.auth_challenge = None
        self.challenge_delivered = False
        self.delivered_callbacks = []
        self.generated = {}
        self.work = root / "pod-work"
        self.work.mkdir()

    def kube(self, args, data=None, timeout=45, check=True):
        reply = b''
        if args[0] == 'apply':
            self.policies.append(json.loads(data))
        elif args[0] == 'create':
            manifest = json.loads(data)
            name = manifest['metadata']['name']
            if manifest['kind'] == 'Pod':
                assert name not in self.pods
                # Enforce real Kubernetes RWOP semantics across ALL volumes of ALL live Pods.
                new_claims = [
                    volume['persistentVolumeClaim']['claimName']
                    for volume in manifest['spec'].get('volumes', [])
                    if 'persistentVolumeClaim' in volume
                ]
                for claim in new_claims:
                    assert all(
                        not any(volume.get('persistentVolumeClaim', {}).get('claimName') == claim
                                for volume in pod.get('spec', {}).get('volumes', []))
                        for pod in self.pods.values()
                    ), f'RWOP violation on claim {claim} while creating {name}'
                self.pods[name] = {**manifest, 'status': {'podIP': '10.10.10.10', 'phase': 'Succeeded' if manifest['metadata'].get('annotations', {}).get('aidash/role') == 'profile_snapshotter' else 'Running'}}
                self.pod_events.append(('create', name, new_claims))
                if manifest['metadata'].get('annotations', {}).get('aidash/role') == 'profile_snapshotter':
                    self.snapshot_started.set()
                    if self.wait_snapshot_gate:
                        self.snapshot_release.wait(3)
            else:
                self.claims.setdefault(name, manifest)
        elif args[0] == 'get':
            source = self.pods if args[1] == 'pod' else self.claims
            if len(args) >= 4 and args[2] == '-l':
                key, value = args[3].split('=', 1)
                items = [
                    item for item in source.values()
                    if item.get('metadata', {}).get('labels', {}).get(key) == value
                ]
                reply = json.dumps({'items': items}).encode()
            else:
                found = source.get(args[2])
                reply = json.dumps(found).encode() if found else b''
        elif args[0] == 'delete':
            if args[1] == 'pod':
                self.pods.pop(args[2], None)
                self.pod_events.append(('delete_pod', args[2], []))
                self.stopped.set()
            else:
                self.claims.pop(args[2], None)
                self.pod_events.append(('delete_pvc', args[2], []))
        elif args[0] == 'exec':
            if args[1] != '-i':
                assert args[1] in self.pods and args[-2:] == ['/opt/aidash/account_sign_in.py', '--read-challenge']
                if self.challenge_delivered:
                    return SimpleNamespace(returncode=2, stdout=b'', stderr=b'')
                if not self.auth_challenge:
                    return SimpleNamespace(returncode=1, stdout=b'', stderr=b'')
                return SimpleNamespace(returncode=0, stdout=json.dumps(self.auth_challenge).encode(), stderr=b'')
            assert args[2] in self.pods
            if args[-2:] == ['/opt/aidash/account_sign_in.py', '--deliver-callback']:
                if not self.auth_challenge:
                    return SimpleNamespace(returncode=1, stdout=b'', stderr=b'')
                if self.challenge_delivered:
                    return SimpleNamespace(returncode=2, stdout=b'', stderr=b'')
                payload = json.loads(data)
                if 'wrong' in payload['callback_url']:
                    return SimpleNamespace(returncode=3, stdout=b'', stderr=b'')
                self.delivered_callbacks.append(payload['callback_url'])
                self.challenge_delivered = True
                return SimpleNamespace(returncode=0, stdout=b'{"delivered":true}', stderr=b'')
            if args[-2:] == ['/opt/aidash/external_agent_files.py', 'manifest']:
                reply = json.dumps(external_agent_files.workspace_manifest(self.work)).encode()
                return SimpleNamespace(returncode=0, stdout=reply, stderr=b'')
            for path, contents in self.generated.items():
                target = self.work / path
                target.parent.mkdir(parents=True, exist_ok=True)
                target.write_bytes(contents)
            self.executions.append((args, json.loads(data)))
            op_name = args[2]
            if op_name in self.op_running:
                self.op_running[op_name].set()
            self.running.set()
            if op_name in self.op_release:
                self.op_release[op_name].wait(3)
            if self.pause or op_name in self.paused_ops:
                self.stopped.wait(2)
                return SimpleNamespace(returncode=1, stdout=b'', stderr=b'')
            reply = json.dumps({'status': 'stopped', 'reason': 'end_turn', 'records': []}).encode()
        else:
            assert args[0] == 'wait'
        return SimpleNamespace(returncode=0, stdout=reply, stderr=b'')

    def require_disk(self, incoming):
        assert incoming >= 0

    def kube_file(self, args, source=None, destination=None, timeout=45):
        assert args[2] in self.pods
        if args[-4] == '/usr/local/bin/aidash-acp':
            data = source.read()
            if len(data) > 1024 * 1024:
                raise subprocess.CalledProcessError(1, args)
            if self.pause:
                for record in (queued_prompt(), first_reply()):
                    destination.write(json.dumps(record).encode() + b'\n')
                destination.write(b'{"actor":"external_agent"')
                destination.flush()
            result = self.kube(args, data, timeout=timeout, check=False)
            if result.returncode:
                raise subprocess.CalledProcessError(result.returncode, args)
            destination.write(result.stdout)
            return
        action, path, size, digest = args[-4:]
        if action == 'stage':
            with external_agent_files.workspace_file(self.work, path, create=True) as target:
                assert external_agent_files.copy_exact(source, target, int(size)) == digest
        else:
            assert action == 'fetch'
            with external_agent_files.workspace_file(self.work, path) as stream:
                assert external_agent_files.copy_exact(stream, destination, int(size)) == digest

    def kube_stream(self, args, request, destination, relay, timeout=45):
        """The streaming helper: the job line, then permission frames and answers."""
        assert args[2] in self.pods and args[-4] == '/usr/local/bin/aidash-acp'
        if len(request) > 1024 * 1024:
            raise subprocess.CalledProcessError(1, args)
        answers = []

        def send(line):
            answers.append(json.loads(line))
            self.permission_answers.append(json.loads(line))
            self.answer_received.set()

        relay.opened(send)
        try:
            for frame in self.permission_frames:
                line = json.dumps({'permission_request': frame}).encode() + b'\n'
                parsed = relay.frame(line)
                assert parsed is not None
                relay.request(parsed)
            if self.permission_frames:
                self.raised.set()
                # The harness blocks until the server answers, then ends.
                self.answer_received.wait(3)
            if self.pause:
                for record in (queued_prompt(), first_reply()):
                    destination.write(json.dumps(record).encode() + b'\n')
                destination.write(b'{"actor":"external_agent"')
                destination.flush()
            result = self.kube(args, request, timeout=timeout, check=False)
            if result.returncode:
                raise subprocess.CalledProcessError(result.returncode, args)
            destination.write(result.stdout)
        finally:
            relay.closed()

    def kube_json(self, args):
        return json.loads(self.kube(args).stdout)


def job(operation=None, profile='b' * 64, harness='codex'):
    return {'operation_id': operation or str(uuid4()), 'profile_id': profile,
            'job': {'harness': harness, 'timeout_seconds': 5,
                    'request': {'operation': 'prompt', 'text': 'Create an editable slide deck'}}}


def terminal(read):
    deadline = time.monotonic() + 3
    while time.monotonic() < deadline:
        result = read()
        if result['status'] in ('completed', 'uncertain', 'failed', 'cancelled'):
            return result
        time.sleep(.01)
    pytest.fail('the External Agent job did not settle')


@pytest.fixture
def runner_endpoint(tmp_path):
    kube = Kubernetes(tmp_path)
    kube.external_agent_jobs = ExternalAgentJobs(kube, PROFILE)
    with ThreadingHTTPServer(('127.0.0.1', 0), Handler) as server:
        server.runner = kube
        thread = Thread(target=server.serve_forever, daemon=True)
        thread.start()

        def request(method, path, body=None, authorized=True):
            headers = {'Authorization': 'Bearer ' + kube.token} if authorized else {}
            if body is not None:
                headers['Content-Type'] = 'application/json'
            conn = HTTPConnection('127.0.0.1', server.server_port, timeout=4)
            try:
                conn.request(method, '/v3/external-agent-jobs' + path,
                             None if body is None else json.dumps(body), headers)
                response = conn.getresponse()
                return response.status, json.loads(response.read())
            finally:
                conn.close()

        try:
            yield kube, request
        finally:
            server.shutdown()
            thread.join(timeout=3)


def test_runner_admits_one_fixed_launch_and_links_only_its_profile(runner_endpoint):
    kube, request = runner_endpoint
    item = job()
    path = '/' + item['operation_id']
    status, _ = request('POST', '', item, authorized=False)
    assert status == 401
    assert request('GET', '') == (200, {
        'protocol': 'aidash-external-agent-jobs/1',
        'verified': True,
        'sign_in': True,
        'capabilities': {
            'profile_modes': ['master_serialized'],
            'snapshot_strategy': 'serialized',
            'structured_failures': True,
            'credential_generation': True,
            'gateway_ephemeral_profile': True,
        },
    })
    assert request('POST', '', item)[0] == 200
    settled = terminal(lambda: request('GET', path)[1])
    assert settled['reply'] == {'status': 'stopped', 'reason': 'end_turn', 'records': []}
    assert request('POST', '', item)[1] == settled
    item['job']['request']['text'] = 'Different work'
    assert request('POST', '', item)[0] == 409
    [(argv, delivered)] = kube.executions
    assert argv[-4:] == ['/usr/local/bin/aidash-acp', '/opt/aidash/adapters/node_modules/.bin', '/profile', '/work']
    assert delivered['request']['text'] == 'Create an editable slide deck'
    [(name, claim)] = kube.claims.items()
    assert claim['spec']['accessModes'] == ['ReadWriteOncePod']
    record = kube.external_agent_jobs.read(item['operation_id'])
    manifest = kube.external_agent_jobs.manifest({**record, 'job': item['job']})
    pod = manifest['spec']
    assert not pod['automountServiceAccountToken'] and not pod['hostNetwork']
    assert pod['runtimeClassName'] == 'runsc'
    assert pod['volumes'][0]['persistentVolumeClaim']['claimName'] == name
    assert all('persistentVolumeClaim' not in volume for volume in pod['volumes'][1:])
    assert kube.policies[0]['spec']['egress'] == [{'to': [{'ipBlock': {'cidr': '192.0.2.20/32'}}],
                                                    'ports': [{'protocol': 'TCP', 'port': 3128}]}]
    assert request('POST', path + '/ack')[1] == {'acknowledged': True}
    assert 'reply' not in request('GET', path)[1]
    assert not kube.pods


def test_profile_keys_change_for_another_person_or_harness(runner_endpoint):
    kube, request = runner_endpoint
    requests = [job(), job(profile='c' * 64), job(harness='antigravity')]
    for item in requests:
        assert request('POST', '', item)[0] == 200
        path = '/' + item['operation_id']
        assert terminal(lambda path=path: request('GET', path)[1])['status'] == 'completed'
    assert len(kube.claims) == len(requests)
    invalid = job()
    invalid['job']['request']['argv'] = ['/bin/sh']
    assert request('POST', '', invalid)[0] == 400
    assert len(kube.executions) == len(requests)


def queued_prompt():
    return {'actor': 'external_agent', 'source': 'client', 'sequence': 1,
            'observed_at_unix_ms': 1000, 'session_id': 'delegated',
            'method': 'session/prompt', 'payload': {'phase': 'queued',
            'prompt': [{'type': 'text', 'text': 'Create an editable slide deck'}]}}


def first_reply():
    return {'actor': 'external_agent', 'source': 'live', 'sequence': 2,
            'observed_at_unix_ms': 1400, 'session_id': 'delegated',
            'method': 'session/update', 'payload': {'sessionUpdate': 'agent_message_chunk',
            'content': {'type': 'text', 'text': 'Draft started'}}}


def test_cancel_after_dispatch_keeps_complete_records_and_retires_the_pod(runner_endpoint):
    kube, request = runner_endpoint
    kube.pause = True
    item = job()
    assert request('POST', '', item)[0] == 200
    assert kube.running.wait(2)
    path = '/' + item['operation_id']
    assert request('POST', path + '/cancel')[0] == 200
    result = terminal(lambda: request('GET', path)[1])
    assert result['status'] == 'uncertain'
    assert result['reply']['records'] == [queued_prompt(), first_reply()]
    assert result['reply']['history_truncated'] is True
    assert result['reply']['session'] == 'delegated'
    assert kube.stopped.is_set() and not kube.pods
    assert len(kube.executions) == 1
    assert request('POST', path + '/ack')[1] == {'acknowledged': True}
    assert 'reply' not in request('GET', path)[1]


def test_restart_retires_dispatched_pod_without_delivering_again(tmp_path: Path):
    kube = Kubernetes(tmp_path)
    item = job()
    operation = item['operation_id']
    directory = tmp_path / 'external-agent-jobs'
    directory.mkdir()
    save(directory / (operation + '.json'), {'job': item['job'], 'operation_id': operation,
                                             'profile': 'c' * 64, 'digest': 'old-digest',
                                             'status': 'dispatching', 'cancel': False})
    journal = directory / (operation + '.acp-history')
    journal.write_bytes(json.dumps(queued_prompt()).encode() + b'\n{"actor":')
    name = 'acp-job-' + operation
    kube.pods[name] = {'metadata': {'annotations': {'aidash/digest': 'old-digest'}}}
    jobs = ExternalAgentJobs(kube, PROFILE)
    result = terminal(lambda: jobs.status(operation))
    assert result['status'] == 'uncertain'
    assert result['reply']['records'] == [queued_prompt()]
    assert result['reply']['history_truncated'] is True
    assert not journal.exists()
    assert not kube.executions and not kube.pods
    assert 'job' not in jobs.read(operation)


def test_utf8_prompt_uses_the_worker_byte_budget(runner_endpoint):
    kube, request = runner_endpoint
    item = job()
    item['job']['request']['text'] = '日本' * 100000
    path = '/' + item['operation_id']
    assert request('POST', '', item)[0] == 200
    assert terminal(lambda: request('GET', path)[1])['status'] == 'completed'
    assert kube.executions[0][1] == item['job']


def test_a_lone_surrogate_is_refused_as_a_bad_request(runner_endpoint):
    kube, request = runner_endpoint
    item = job()
    item['job']['request']['text'] = '\ud800'
    assert request('POST', '', item)[0] == 400
    assert kube.executions == []


def test_same_profile_waits_for_retirement_and_queued_jobs_can_cancel(runner_endpoint):
    kube, request = runner_endpoint
    kube.pause = True
    first, second, abandoned = job(), job(), job()
    paths = ['/' + item['operation_id'] for item in (first, second, abandoned)]
    assert request('POST', '', first)[0] == 200
    assert kube.running.wait(2)
    assert request('POST', '', second)[1]['status'] == 'accepted'
    assert request('POST', '', abandoned)[1]['status'] == 'accepted'
    assert request('POST', paths[2] + '/cancel')[1]['status'] == 'cancelled'
    assert list(kube.pods) == ['acp-job-' + first['operation_id']]

    kube.pause = False
    assert request('POST', paths[0] + '/cancel')[0] == 200
    assert terminal(lambda: request('GET', paths[0])[1])['status'] == 'uncertain'
    assert terminal(lambda: request('GET', paths[1])[1])['status'] == 'completed'
    assert [args[2] for args, _ in kube.executions] == [
        'acp-job-' + first['operation_id'], 'acp-job-' + second['operation_id'],
    ]
    assert not kube.pods


def test_stop_before_delivery_fences_a_delayed_dispatch(runner_endpoint):
    kube, request = runner_endpoint
    item = job()
    path = '/' + item['operation_id']
    assert request('POST', path + '/cancel')[1]['status'] == 'cancelled'
    assert request('POST', '', item)[1]['status'] == 'cancelled'
    assert not kube.claims and not kube.executions



def test_authentication_challenge_relays_one_use_loopback_callback(runner_endpoint):
    kube, request = runner_endpoint
    kube.pause = True
    item = job()
    item['job']['request'] = {'operation': 'authenticate'}
    path = '/' + item['operation_id']
    assert request('GET', '')[1]['sign_in'] is True
    assert request('POST', '', item)[0] == 200
    assert kube.running.wait(2)
    assert request('GET', path + '/auth', authorized=False)[0] == 401
    assert request('GET', path + '/auth')[0] == 404
    challenge = {
        'flow': 'loopback_redirect',
        'harness': 'codex',
        'authorization_url': 'https://auth.openai.com/oauth/authorize?response_type=code&redirect_uri=http%3A%2F%2F127.0.0.1%3A1455%2Fauth%2Fcallback&state=ok-state',
        'callback_host': '127.0.0.1',
        'callback_port': 1455,
        'callback_path': '/auth/callback',
    }
    kube.auth_challenge = challenge
    status, observed = request('GET', path + '/auth')
    assert status == 200 and observed == challenge
    [(argv, delivered)] = kube.executions
    assert argv[-2:] == ['/usr/bin/python3', '/opt/aidash/account_sign_in.py']
    assert delivered == {'job': item['job']}
    assert 'aidash-external-agent-screen' not in next(iter(kube.pods.values()))['metadata']['labels']
    assert request('POST', path + '/auth/callback', {'callback_url': 'http://127.0.0.1:1455/auth/callback?code=wrong&state=bad'})[0] == 400
    callback = 'http://127.0.0.1:1455/auth/callback?code=one-use&state=ok-state'
    assert request('POST', path + '/auth/callback', {'callback_url': callback}) == (200, {'delivered': True})
    assert kube.delivered_callbacks == [callback]
    assert request('POST', path + '/auth/callback', {'callback_url': callback})[0] == 409
    assert request('GET', path + '/auth')[0] == 409
    assert request('POST', path + '/cancel')[0] == 200
    terminal(lambda: request('GET', path)[1])
    assert request('GET', path + '/auth')[0] == 404



def test_files_are_verified_before_dispatch_and_artifacts_remain_until_ack(runner_endpoint):
    kube, request = runner_endpoint
    item = job()
    path = '/' + item['operation_id']
    source = b'versioned input'
    result = b'an editable deck'
    file_id = str(uuid4())
    item['files'] = [{'id': file_id, 'path': 'materials/brief.txt', 'size': len(source),
                      'digest': hashlib.sha256(source).hexdigest()}]
    kube.generated = {'answer/deck.pptx': result}
    (kube.work / 'excluded-link').symlink_to(kube.work / 'materials/brief.txt')
    assert request('POST', '', item)[1]['status'] == 'awaiting_files'
    assert request('POST', path + '/start')[0] == 409
    assert not kube.executions
    chunk = {'data': base64.b64encode(source).decode()}
    assert request('POST', f'{path}/inputs/{file_id}', chunk) == (200, {'received': len(source)})
    assert request('POST', f'{path}/inputs/{file_id}', chunk)[0] == 200
    assert request('POST', f'{path}/inputs/{file_id}', {'data': base64.b64encode(b'wrong').decode()})[0] == 409
    assert request('POST', path + '/start')[0] == 200
    finished = terminal(lambda: request('GET', path)[1])
    assert finished['status'] == 'completed'
    assert (kube.work / 'materials/brief.txt').read_bytes() == source
    assert len(kube.executions) == 1
    [artifact] = finished['artifacts']
    assert artifact['path'] == 'answer/deck.pptx'
    assert artifact['digest'] == hashlib.sha256(result).hexdigest()
    url = f"{path}/artifacts/{artifact['id']}?offset=3"
    assert base64.b64decode(request('GET', url)[1]['data']) == result[3:]
    assert request('POST', path + '/ack')[0] == 200
    assert request('GET', url)[0] == 404


def test_claude_gateway_is_transient_in_memory_and_enforces_origin_and_network_policy(tmp_path: Path):
    kube = Kubernetes(tmp_path)
    profile = {
        **PROFILE,
        'gateway_ip': '10.96.0.90',
        'gateway_port': 8950,
        'gateway_origin': 'http://10.96.0.90:8950',
        'extra_gateways': [{'ip': '10.96.0.91', 'port': 8950, 'origin': 'http://10.96.0.91:8950'}],
    }
    jobs = ExternalAgentJobs(kube, profile)
    assert kube.policies[0]['spec']['egress'] == [
        {'to': [{'ipBlock': {'cidr': '192.0.2.20/32'}}], 'ports': [{'protocol': 'TCP', 'port': 3128}]},
        {'to': [{'ipBlock': {'cidr': '10.96.0.90/32'}}], 'ports': [{'protocol': 'TCP', 'port': 8950}]},
        {'to': [{'ipBlock': {'cidr': '10.96.0.91/32'}}], 'ports': [{'protocol': 'TCP', 'port': 8950}]},
    ]
    kube.external_agent_jobs = jobs

    with ThreadingHTTPServer(('127.0.0.1', 0), Handler) as server:
        server.runner = kube
        thread = Thread(target=server.serve_forever, daemon=True)
        thread.start()

        def request(method, path, body=None):
            headers = {'Authorization': 'Bearer ' + kube.token}
            if body is not None:
                headers['Content-Type'] = 'application/json'
            conn = HTTPConnection('127.0.0.1', server.server_port, timeout=4)
            try:
                conn.request(method, '/v3/external-agent-jobs' + path,
                             None if body is None else json.dumps(body), headers)
                response = conn.getresponse()
                return response.status, json.loads(response.read())
            finally:
                conn.close()

        try:
            operation = str(uuid4())
            gateway = {
                'base_url': f'http://10.96.0.90:8950/v3/external-agent-gateway/{operation}',
                'headers': {'x-aidash-external-agent-gateway': 'ephemeral-hmac-token-1'},
            }
            item = {
                'operation_id': operation,
                'profile_id': 'b' * 64,
                'job': {
                    'harness': 'claude_code',
                    'timeout_seconds': 5,
                    'request': {'operation': 'prompt', 'text': 'Use gateway'},
                    'gateway': gateway,
                },
            }
            # Disallowed harnesses, operations, and origins are rejected.
            bad_harness = {**item, 'operation_id': str(uuid4()), 'job': {**item['job'], 'harness': 'codex'}}
            assert request('POST', '', bad_harness)[0] == 400
            bad_op = {**item, 'operation_id': str(uuid4()),
                      'job': {**item['job'], 'request': {'operation': 'authenticate'}}}
            assert request('POST', '', bad_op)[0] == 400
            bad_origin = {**item, 'operation_id': str(uuid4()),
                          'job': {**item['job'], 'gateway': {**gateway, 'base_url': 'http://10.96.0.99:8950/v3/x'}}}
            assert request('POST', '', bad_origin)[0] == 400
            bad_headers = {**item, 'operation_id': str(uuid4()),
                           'job': {**item['job'], 'gateway': {**gateway, 'headers': {'bad\nheader': 'x'}}}}
            assert request('POST', '', bad_headers)[0] == 400

            assert request('POST', '', item)[0] == 200
            settled = terminal(lambda: request('GET', '/' + operation)[1])
            assert settled['status'] == 'completed'
            assert kube.executions[0][1]['gateway'] == gateway

            # Journal file on disk must never contain gateway object, header name, or token.
            journal_text = (tmp_path / 'external-agent-jobs' / f'{operation}.json').read_text(encoding='utf-8')
            assert 'ephemeral-hmac-token-1' not in journal_text
            assert 'x-aidash-external-agent-gateway' not in journal_text
            assert '"gateway"' not in journal_text
            assert not jobs.transient_gateways

            # Idempotent retry with a freshly minted token returns the same settled job without 409.
            refreshed = {**item, 'job': {**item['job'], 'gateway': {
                **gateway, 'headers': {'x-aidash-external-agent-gateway': 'ephemeral-hmac-token-2'},
            }}}
            assert request('POST', '', refreshed) == (200, settled)

            # Removing gateway on retry changes requires_gateway and conflicts with 409.
            without_gateway = {**item, 'job': {k: v for k, v in item['job'].items() if k != 'gateway'}}
            assert request('POST', '', without_gateway)[0] == 409

            # Dedicated IP-group origin in extra_gateways is also admitted.
            dedicated_op = str(uuid4())
            dedicated_item = {
                'operation_id': dedicated_op,
                'profile_id': 'b' * 64,
                'job': {
                    'harness': 'claude_code',
                    'timeout_seconds': 5,
                    'request': {'operation': 'prompt', 'text': 'Use dedicated gateway'},
                    'gateway': {
                        'base_url': f'http://10.96.0.91:8950/v3/external-agent-gateway/{dedicated_op}',
                        'headers': {'x-aidash-external-agent-gateway': 'dedicated-token'},
                    },
                },
            }
            assert request('POST', '', dedicated_item)[0] == 200
            assert terminal(lambda: request('GET', '/' + dedicated_op)[1])['status'] == 'completed'
        finally:
            server.shutdown()
            thread.join(timeout=3)


def test_restart_fails_unstarted_gateway_job_cleanly_without_creating_pod(tmp_path: Path):
    kube = Kubernetes(tmp_path)
    operation = str(uuid4())
    directory = tmp_path / 'external-agent-jobs'
    directory.mkdir()
    save(directory / f'{operation}.json', {
        'operation_id': operation,
        'profile': 'c' * 64,
        'digest': 'd' * 64,
        'status': 'accepted',
        'requires_gateway': True,
        'job': {'harness': 'claude_code', 'timeout_seconds': 5,
                'request': {'operation': 'prompt', 'text': 'Use gateway'}},
        'image': PROFILE['image'],
        'cancel': False,
        'accepted_at': 1.0,
    })
    jobs = ExternalAgentJobs(kube, PROFILE)
    settled = terminal(lambda: jobs.status(operation))
    assert settled['status'] == 'failed'
    assert not kube.pods and not kube.executions


def asked(request, path, wait=3):
    """Poll the job until the Runner reports its pending permission requests."""
    deadline = time.monotonic() + wait
    while time.monotonic() < deadline:
        status, view = request('GET', path)
        if view.get('permissions'):
            return view['permissions']
        time.sleep(.01)
    pytest.fail('the Runner reported no permission request')


def test_runner_reports_a_pending_permission_request_and_relays_the_answer_once(runner_endpoint):
    kube, request = runner_endpoint
    kube.permission_frames = [{'id': 'p1', 'kind': 'execute', 'title': 'cargo build',
                               'locations': ['/work/Cargo.toml'], 'wait_seconds': 600}]
    item = job()
    path = '/' + item['operation_id']
    assert request('POST', '', item)[0] == 200
    [pending] = asked(request, path)
    assert pending['id'] == 'p1' and pending['kind'] == 'execute' and pending['state'] == 'pending'
    assert pending['locations'] == ['/work/Cargo.toml']
    assert 'rawInput' not in pending
    assert request('POST', path + '/permissions/p1', {'answer': 'allow_forever'})[0] == 400
    assert request('POST', path + '/permissions/p1', {'answer': 'allow_once'})[0] == 200
    assert kube.permission_answers == [{'permission_answer': {'id': 'p1', 'answer': 'allow_once'}}]
    # A second answer to the same request, and an answer to an unknown one, are refused.
    assert request('POST', path + '/permissions/p1', {'answer': 'reject_once'})[0] == 409
    assert request('POST', path + '/permissions/other', {'answer': 'reject_once'})[0] == 409
    settled = terminal(lambda: request('GET', path)[1])
    assert settled['status'] == 'completed' and 'permissions' not in settled
    assert len(kube.permission_answers) == 1


def test_runner_refuses_an_answer_once_the_helper_has_ended(runner_endpoint):
    kube, request = runner_endpoint
    kube.permission_frames = [{'id': 'p1', 'kind': 'fetch', 'title': None, 'locations': [], 'wait_seconds': 5}]
    kube.answer_received.set()
    item = job()
    path = '/' + item['operation_id']
    assert request('POST', '', item)[0] == 200
    terminal(lambda: request('GET', path)[1])
    assert request('POST', path + '/permissions/p1', {'answer': 'allow_once'})[0] == 409
    assert kube.permission_answers == []


def test_runner_ignores_a_malformed_permission_frame():
    from external_agent_jobs import PermissionRelay
    assert PermissionRelay.frame(b'{"actor":"external_agent"}\n') is None
    assert PermissionRelay.frame(b'{"permission_request":{"id":"bad id"}}\n') is None
    assert PermissionRelay.frame(b'{"permission_request":{"id":"p1","kind":3,"wait_seconds":1}}\n') is None
    assert PermissionRelay.frame(b'{"permission_request":{"id":"p1","kind":null,"wait_seconds":1}}\n') == {
        'id': 'p1', 'kind': None, 'title': None, 'locations': [], 'wait_seconds': 1}


def _serve(tmp_path: Path, profile: dict):
    kube = Kubernetes(tmp_path)
    kube.external_agent_jobs = ExternalAgentJobs(kube, profile)
    server = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
    server.runner = kube
    thread = Thread(target=server.serve_forever, daemon=True)
    thread.start()

    def request(method, path, body=None):
        headers = {'Authorization': 'Bearer ' + kube.token}
        if body is not None:
            headers['Content-Type'] = 'application/json'
        conn = HTTPConnection('127.0.0.1', server.server_port, timeout=4)
        try:
            conn.request(method, '/v3/external-agent-jobs' + path,
                         None if body is None else json.dumps(body), headers)
            response = conn.getresponse()
            return response.status, json.loads(response.read())
        finally:
            conn.close()

    def close():
        server.shutdown()
        server.server_close()
        thread.join(timeout=3)

    return kube, request, close


def test_api_key_gateway_ephemeral_snapshot_runs_parallel_without_master_pvc(tmp_path: Path):
    profile = {
        **PROFILE,
        'gateway_ip': '10.96.0.90',
        'gateway_port': 8950,
        'gateway_origin': 'http://10.96.0.90:8950',
    }
    kube, request, close = _serve(tmp_path, profile)
    try:
        first, second = str(uuid4()), str(uuid4())
        kube.op_running['acp-job-' + first] = Event()
        kube.op_running['acp-job-' + second] = Event()
        release = Event()
        kube.op_release['acp-job-' + first] = release
        kube.op_release['acp-job-' + second] = release

        for op in (first, second):
            payload = {
                'operation_id': op,
                'profile_id': 'b' * 64,
                'profile_mode': 'ephemeral_snapshot',
                'credential_generation': 3,
                'job': {
                    'harness': 'claude_code',
                    'timeout_seconds': 5,
                    'request': {'operation': 'prompt', 'text': 'Gateway parallel'},
                    'gateway': {
                        'base_url': f'http://10.96.0.90:8950/v3/external-agent-gateway/{op}',
                        'headers': {'x-aidash-external-agent-gateway': 'token-' + op},
                    },
                },
            }
            status, accepted = request('POST', '', payload)
            assert status == 200
            assert accepted['effective_profile_mode'] == 'ephemeral_snapshot'
            assert accepted['credential_generation'] == 3

        assert kube.op_running['acp-job-' + first].wait(2)
        assert kube.op_running['acp-job-' + second].wait(2)
        # Neither Pod mounts or creates any PVC.
        assert not kube.claims
        for pod in kube.pods.values():
            assert all('persistentVolumeClaim' not in vol for vol in pod['spec']['volumes'])
            env = {item['name']: item['value'] for item in pod['spec']['containers'][0]['env']}
            assert env['AIDASH_ACP_SESSION_DIR'] == '/session'

        release.set()
        for op in (first, second):
            settled = terminal(lambda op=op: request('GET', '/' + op)[1])
            assert settled['status'] == 'completed'
            assert settled['effective_profile_mode'] == 'ephemeral_snapshot'
            assert settled['credential_generation'] == 3
        assert not kube.pods and not kube.claims
    finally:
        close()


def test_csi_clone_runs_parallel_pods_and_cleans_up_cloned_pvcs(tmp_path: Path):
    profile = {**PROFILE, 'snapshot_strategy': 'csi_clone'}
    kube, request, close = _serve(tmp_path, profile)
    try:
        health_status, health = request('GET', '')
        assert health_status == 200
        assert health['capabilities']['profile_modes'] == ['ephemeral_snapshot', 'master_serialized']
        assert health['capabilities']['snapshot_strategy'] == 'csi_clone'

        first, second = str(uuid4()), str(uuid4())
        kube.op_running['acp-job-' + first] = Event()
        kube.op_running['acp-job-' + second] = Event()
        release = Event()
        kube.op_release['acp-job-' + first] = release
        kube.op_release['acp-job-' + second] = release

        for op in (first, second):
            item = {**job(operation=op), 'profile_mode': 'ephemeral_snapshot', 'credential_generation': 7}
            status, accepted = request('POST', '', item)
            assert status == 200
            assert accepted['effective_profile_mode'] == 'ephemeral_snapshot'
            assert accepted['credential_generation'] == 7

        assert kube.op_running['acp-job-' + first].wait(2)
        assert kube.op_running['acp-job-' + second].wait(2)

        master_claims = [name for name in kube.claims if not name.startswith('acp-profile-job-')]
        clone_claims = [name for name in kube.claims if name.startswith('acp-profile-job-')]
        assert len(master_claims) == 1
        assert len(clone_claims) == 2
        for name in clone_claims:
            assert kube.claims[name]['spec']['dataSource'] == {
                'kind': 'PersistentVolumeClaim',
                'name': master_claims[0],
            }

        release.set()
        for op in (first, second):
            settled = terminal(lambda op=op: request('GET', '/' + op)[1])
            assert settled['status'] == 'completed'
            assert request('POST', '/' + op + '/ack')[0] == 200
        assert not kube.pods
        # Cloned job PVCs are deleted while the master PVC remains.
        assert list(kube.claims) == master_claims
    finally:
        close()


def test_snapshotter_pod_releases_master_rwop_before_execution_and_runs_parallel(tmp_path: Path):
    profile = {**PROFILE, 'snapshot_strategy': 'snapshotter_pod'}
    kube, request, close = _serve(tmp_path, profile)
    try:
        first, second = str(uuid4()), str(uuid4())
        kube.op_running['acp-job-' + first] = Event()
        kube.op_running['acp-job-' + second] = Event()
        release = Event()
        kube.op_release['acp-job-' + first] = release
        kube.op_release['acp-job-' + second] = release

        for op in (first, second):
            item = {**job(operation=op), 'profile_mode': 'ephemeral_snapshot'}
            assert request('POST', '', item)[0] == 200

        assert kube.op_running['acp-job-' + first].wait(2)
        assert kube.op_running['acp-job-' + second].wait(2)
        # Snapshotter Pods must be deleted before execution Pods start.
        for op in (first, second):
            snap_name = 'acp-snap-' + op
            exec_name = 'acp-job-' + op
            snap_del = next(i for i, e in enumerate(kube.pod_events) if e[:2] == ('delete_pod', snap_name))
            exec_create = next(i for i, e in enumerate(kube.pod_events) if e[:2] == ('create', exec_name))
            assert snap_del < exec_create
            assert snap_name not in kube.pods

        release.set()
        for op in (first, second):
            assert terminal(lambda op=op: request('GET', '/' + op)[1])['status'] == 'completed'
        assert not kube.pods
        assert all(not name.startswith('acp-profile-job-') for name in kube.claims)
    finally:
        close()


def test_master_serialized_barrier_does_not_drain_running_snapshots_and_blocks_new_ones(tmp_path: Path):
    profile = {**PROFILE, 'snapshot_strategy': 'snapshotter_pod'}
    kube, request, close = _serve(tmp_path, profile)
    try:
        snap_a, master_m, snap_b = str(uuid4()), str(uuid4()), str(uuid4())
        kube.op_running['acp-job-' + snap_a] = Event()
        kube.op_running['acp-job-' + master_m] = Event()
        kube.op_running['acp-job-' + snap_b] = Event()
        release_a = Event()
        release_m = Event()
        kube.op_release['acp-job-' + snap_a] = release_a
        kube.op_release['acp-job-' + master_m] = release_m

        assert request('POST', '', {**job(operation=snap_a), 'profile_mode': 'ephemeral_snapshot'})[0] == 200
        assert kube.op_running['acp-job-' + snap_a].wait(2)

        # MasterSerialized starts immediately WITHOUT waiting for running snap_a execution Pod!
        auth_job = {
            **job(operation=master_m),
            'profile_mode': 'master_serialized',
            'job': {'harness': 'codex', 'timeout_seconds': 5, 'request': {'operation': 'authenticate'}},
        }
        assert request('POST', '', auth_job)[0] == 200
        assert kube.op_running['acp-job-' + master_m].wait(2)
        assert not release_a.is_set()

        # New snapshot snap_b is blocked until master_m finishes.
        assert request('POST', '', {**job(operation=snap_b), 'profile_mode': 'ephemeral_snapshot'})[0] == 200
        assert not kube.op_running['acp-job-' + snap_b].wait(0.15)
        assert 'acp-snap-' + snap_b not in kube.pods

        # Finish master_m -> snap_b proceeds even if snap_a is still running.
        release_m.set()
        assert terminal(lambda: request('GET', '/' + master_m)[1])['status'] == 'completed'
        assert kube.op_running['acp-job-' + snap_b].wait(2)

        release_a.set()
        assert terminal(lambda: request('GET', '/' + snap_a)[1])['status'] == 'completed'
        assert terminal(lambda: request('GET', '/' + snap_b)[1])['status'] == 'completed'
        assert not kube.pods
    finally:
        close()


def test_master_serialized_waits_for_in_flight_snapshot_creation(tmp_path: Path):
    profile = {**PROFILE, 'snapshot_strategy': 'snapshotter_pod'}
    kube, request, close = _serve(tmp_path, profile)
    try:
        snap_a, master_m = str(uuid4()), str(uuid4())
        kube.wait_snapshot_gate = True
        kube.snapshot_release.clear()
        kube.op_running['acp-job-' + master_m] = Event()

        assert request('POST', '', {**job(operation=snap_a), 'profile_mode': 'ephemeral_snapshot'})[0] == 200
        assert kube.snapshot_started.wait(2)

        auth_job = {
            **job(operation=master_m),
            'job': {'harness': 'codex', 'timeout_seconds': 5, 'request': {'operation': 'authenticate'}},
        }
        assert request('POST', '', auth_job)[0] == 200
        assert not kube.op_running['acp-job-' + master_m].wait(0.15)

        kube.snapshot_release.set()
        assert kube.op_running['acp-job-' + master_m].wait(2)
        assert terminal(lambda: request('GET', '/' + snap_a)[1])['status'] == 'completed'
        assert terminal(lambda: request('GET', '/' + master_m)[1])['status'] == 'completed'
    finally:
        close()


def test_ephemeral_snapshot_fallback_validation_and_partial_history_permissions(tmp_path: Path):
    # Exclude codex from cloneable_harnesses so it falls back to master_serialized.
    profile = {**PROFILE, 'snapshot_strategy': 'csi_clone', 'cloneable_harnesses': ['claude_code']}
    kube, request, close = _serve(tmp_path, profile)
    try:
        codex_item = {**job(harness='codex'), 'profile_mode': 'ephemeral_snapshot'}
        status, accepted = request('POST', '', codex_item)
        assert status == 200
        assert accepted['effective_profile_mode'] == 'master_serialized'
        assert terminal(lambda: request('GET', '/' + codex_item['operation_id'])[1])['status'] == 'completed'

        # Invalid modes / authenticate with ephemeral_snapshot / invalid generation rejected.
        bad_auth = {
            **job(),
            'profile_mode': 'ephemeral_snapshot',
            'job': {'harness': 'claude_code', 'timeout_seconds': 5, 'request': {'operation': 'authenticate'}},
        }
        assert request('POST', '', bad_auth)[0] == 400
        assert request('POST', '', {**job(), 'profile_mode': 'bogus'})[0] == 400
        assert request('POST', '', {**job(), 'credential_generation': -1})[0] == 400
        assert request('POST', '', {**job(), 'credential_generation': True})[0] == 400

        # EphemeralSnapshot with claude_code preserves permission relay and partial history on cancel.
        kube.permission_frames = [{'id': 'p1', 'kind': 'execute', 'title': 'ls', 'locations': ['/work'], 'wait_seconds': 60}]
        kube.pause = True
        perm_item = {**job(harness='claude_code'), 'profile_mode': 'ephemeral_snapshot'}
        path = '/' + perm_item['operation_id']
        assert request('POST', '', perm_item)[0] == 200
        [pending] = asked(request, path)
        assert pending['id'] == 'p1'
        assert request('POST', path + '/permissions/p1', {'answer': 'allow_once'})[0] == 200
        assert request('POST', path + '/cancel')[0] == 200
        settled = terminal(lambda: request('GET', path)[1])
        assert settled['status'] == 'uncertain'
        assert settled['effective_profile_mode'] == 'ephemeral_snapshot'
        assert settled['reply']['records'] == [queued_prompt(), first_reply()]
        assert settled['reply']['history_truncated'] is True
        assert not kube.pods
        assert all(not name.startswith('acp-profile-job-') for name in kube.claims)
    finally:
        close()


def test_restart_cleans_up_orphaned_snapshotter_pods_and_cloned_pvcs(tmp_path: Path):
    kube = Kubernetes(tmp_path)
    active_op = str(uuid4())
    orphan_op = str(uuid4())
    directory = tmp_path / 'external-agent-jobs'
    directory.mkdir()
    save(directory / (active_op + '.json'), {
        'operation_id': active_op, 'profile': 'c' * 64, 'digest': 'act-digest',
        'status': 'dispatching', 'cancel': False,
        'effective_profile_mode': 'ephemeral_snapshot', 'snapshot_mechanism': 'snapshotter_pod',
        'job': job(operation=active_op)['job'],
    })
    kube.pods['acp-job-' + active_op] = {'metadata': {'name': 'acp-job-' + active_op, 'annotations': {'aidash/digest': 'act-digest'}}}
    kube.pods['acp-snap-' + active_op] = {'metadata': {'name': 'acp-snap-' + active_op,
                                                        'labels': {'aidash-external-agent-job': 'true'},
                                                        'annotations': {'aidash/digest': 'act-digest', 'aidash/operation': active_op}}}
    kube.claims['acp-profile-job-' + active_op] = {'metadata': {'name': 'acp-profile-job-' + active_op,
                                                                 'labels': {'aidash-external-agent-job': 'true'},
                                                                 'annotations': {'aidash/operation': active_op}}}
    kube.pods['acp-snap-' + orphan_op] = {'metadata': {'name': 'acp-snap-' + orphan_op,
                                                        'labels': {'aidash-external-agent-job': 'true'},
                                                        'annotations': {'aidash/digest': 'old', 'aidash/operation': orphan_op}}}
    kube.claims['acp-profile-job-' + orphan_op] = {'metadata': {'name': 'acp-profile-job-' + orphan_op,
                                                                 'labels': {'aidash-external-agent-job': 'true'},
                                                                 'annotations': {'aidash/operation': orphan_op}}}
    kube.claims['acp-profile-' + 'c' * 48] = {'metadata': {'name': 'acp-profile-' + 'c' * 48,
                                                            'labels': {'aidash-external-agent': 'true'},
                                                            'annotations': {'aidash/profile': 'c' * 64}}}

    jobs = ExternalAgentJobs(kube, {**PROFILE, 'snapshot_strategy': 'snapshotter_pod'})
    # Orphan resources were cleaned immediately on startup while master PVC remained.
    assert 'acp-snap-' + orphan_op not in kube.pods
    assert 'acp-profile-job-' + orphan_op not in kube.claims
    assert 'acp-profile-' + 'c' * 48 in kube.claims

    result = terminal(lambda: jobs.status(active_op))
    assert result['status'] == 'uncertain'
    assert not kube.pods
    assert list(kube.claims) == ['acp-profile-' + 'c' * 48]
