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

from acp_test_binary import acp_binary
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
        self.binary = None
        self.capabilities = None
        self.pods = {}
        self.claims = {}
        self.policies = []
        self.executions = []
        self.running = Event()
        self.stopped = Event()
        self.pause = False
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
                claim = manifest['spec']['volumes'][0]['persistentVolumeClaim']['claimName']
                assert all(
                    not any(volume.get('persistentVolumeClaim', {}).get('claimName') == claim
                            for volume in pod.get('spec', {}).get('volumes', []))
                    for pod in self.pods.values()
                )
                self.pods[name] = {**manifest, 'status': {'podIP': '10.10.10.10'}}
            else:
                self.claims.setdefault(name, manifest)
        elif args[0] == 'get':
            source = self.pods if args[1] == 'pod' else self.claims
            found = source.get(args[2])
            reply = json.dumps(found).encode() if found else b''
        elif args[0] == 'delete':
            self.pods.pop(args[2], None)
            self.stopped.set()
        elif args[0] == 'exec':
            if args[-1] == '--capabilities':
                assert args[-2] == '/usr/local/bin/aidash-acp'
                if self.capabilities is not None:
                    return SimpleNamespace(returncode=0, stdout=json.dumps(self.capabilities).encode())
                if self.binary:
                    return subprocess.run([self.binary, '--capabilities'], capture_output=True, check=True)
                return SimpleNamespace(returncode=1, stdout=b'')
            helper = 'account-sign-in' if self.binary else '/opt/aidash/account_sign_in.py'
            if args[1] != '-i':
                assert args[1] in self.pods and args[-2:] == [helper, '--read-challenge']
                if self.challenge_delivered:
                    return SimpleNamespace(returncode=2, stdout=b'', stderr=b'')
                if not self.auth_challenge:
                    return SimpleNamespace(returncode=1, stdout=b'', stderr=b'')
                return SimpleNamespace(returncode=0, stdout=json.dumps(self.auth_challenge).encode(), stderr=b'')
            assert args[2] in self.pods
            if args[-2:] == [helper, '--deliver-callback']:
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
            if self.binary and args[-1] == 'manifest':
                return self.run_files(args)
            if args[-2:] == ['/opt/aidash/external_agent_files.py', 'manifest']:
                reply = json.dumps(external_agent_files.workspace_manifest(self.work)).encode()
                return SimpleNamespace(returncode=0, stdout=reply, stderr=b'')
            for path, contents in self.generated.items():
                target = self.work / path
                target.parent.mkdir(parents=True, exist_ok=True)
                target.write_bytes(contents)
            self.executions.append((args, json.loads(data)))
            self.running.set()
            if self.pause:
                self.stopped.wait(2)
                return SimpleNamespace(returncode=1, stdout=b'', stderr=b'')
            reply = json.dumps({'status': 'stopped', 'reason': 'end_turn', 'records': []}).encode()
        else:
            assert args[0] == 'wait'
        return SimpleNamespace(returncode=0, stdout=reply, stderr=b'')

    def require_disk(self, incoming):
        assert incoming >= 0

    def run_files(self, args, source=None, destination=None):
        command = args[args.index('--') + 1:]
        assert command[:2] == ['/usr/local/bin/aidash-acp', 'files']
        return subprocess.run([self.binary, *command[1:]], cwd=self.work, stdin=source,
                              stdout=destination or subprocess.PIPE, check=True)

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
        if self.binary:
            return self.run_files(args, source, destination)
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
    assert request('GET', '') == (200, {'protocol': 'aidash-external-agent-jobs/1', 'verified': True, 'sign_in': True})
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



@pytest.mark.parametrize('version,caps', [
    ('2.0.0', ['account_sign_in', 'job_files', 'acp_process']),
    ('1.0.0-rc1', ['account_sign_in', 'job_files', 'acp_process']),
    ('1.0.0', ['account_sign_in', 'acp_process']),
])
def test_incompatible_image_fails_before_dispatch(runner_endpoint, version, caps):
    kube, request = runner_endpoint
    kube.capabilities = {'protocol_version': version, 'capabilities': caps}
    item = job()
    assert request('POST', '', item)[0] == 200
    finished = terminal(lambda: request('GET', '/' + item['operation_id'])[1])
    assert finished['status'] == 'failed'
    assert not kube.executions and not kube.pods


@pytest.mark.parametrize('rust', [False, True])
def test_authentication_challenge_relays_one_use_loopback_callback(runner_endpoint, rust):
    kube, request = runner_endpoint
    if rust:
        kube.binary = acp_binary()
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
    assert argv[-2:] == (['/usr/local/bin/aidash-acp', 'account-sign-in'] if rust else
                          ['/usr/bin/python3', '/opt/aidash/account_sign_in.py'])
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



@pytest.mark.parametrize('rust', [False, True])
def test_files_are_verified_before_dispatch_and_artifacts_remain_until_ack(runner_endpoint, rust):
    kube, request = runner_endpoint
    if rust:
        kube.binary = acp_binary()
    item = job()
    path = '/' + item['operation_id']
    source = b'versioned input'
    result = b'an editable deck'
    file_id = str(uuid4())
    item['files'] = [{'id': file_id, 'path': 'materials/brief.txt', 'size': len(source),
                      'digest': hashlib.sha256(source).hexdigest()}]
    kube.generated = {'answer/deck.pptx': result}
    (kube.work / 'excluded-link').symlink_to(kube.work / 'materials/brief.txt')
    # Empty tool-created directories with out-of-contract paths must not abort collection on either ABI.
    import sys
    (kube.work / 'empty\\cache').mkdir()
    if sys.platform.startswith('linux'):
        deep_empty = kube.work / 'cache'
        for _ in range(45):
            deep_empty = deep_empty / ('a' * 30)
        deep_empty.mkdir(parents=True)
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
