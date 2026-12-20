"""Freeze both sides of the Runner boundary before switching implementations."""
import io
import json
import os
from pathlib import Path
import tarfile
from threading import RLock
from types import SimpleNamespace
from unittest.mock import Mock
from uuid import UUID

import allocation_usage
import node_guard
from control import Runner
from execution_pod import (ExecutionPodError, execution_manifests,
                           request_identity, verify_adopted_result)
from external_agent_jobs import ExternalAgentJobs
from files_v2 import FileService
from handler_fixture import Handler
from runner_journal import save
from sandbox_v2 import sign_result
from task_pods import TaskPods

FIXTURES = Path(__file__).parent / 'fixtures'


def identifier(n):
    return str(UUID(int=n))


def check_fixture(name, value):
    path = FIXTURES / name
    encoded = (json.dumps(value, indent=2, ensure_ascii=False) + '\n').encode()
    if os.getenv('UPDATE_RUNNER_FIXTURES') == '1':
        path.write_bytes(encoded)
    assert path.read_bytes() == encoded


def receipt():
    start, end = '2026-01-01T00:00:00Z', '2026-01-01T00:00:05Z'
    return dict(protocol='aidash-allocation/1', allocation_id=identifier(15),
                runner_instance=identifier(16), tenant='東京🚀', area_id=identifier(17),
                epoch=1, operation_id=identifier(3), started_at=start, ended_at=end,
                evidence=dict(pod_uid=identifier(15), start_time=start,
                              containers=[dict(name='execution', finished_at=end)]))


def canonical(value, ascii_only=True):
    return json.dumps(value, sort_keys=True, separators=(',', ':'), ensure_ascii=ascii_only)


def test_wire_parity(tmp_path):
    command = dict(code='日本語🚀\n', timeout_seconds=5, extra=[1.25, -2, 1.0])
    identities = []
    for request in (command, dict(command, proxy_credential='one'),
                    dict(command, proxy_credential='two'), dict(command, cwd=None)):
        named = {k: v for k, v in request.items() if k != 'proxy_credential'}
        identities.append(dict(request=request, wire=canonical(named), sha256=request_identity(request)))
    assert len({v['sha256'] for v in identities[:3]}) == 1
    assert identities[-1]['sha256'] != identities[0]['sha256']

    proofs = []
    key = b'public-fixture-key'
    for case in json.loads((FIXTURES / 'helper-protocol-receipts.json').read_bytes()):
        result = dict(case['result'], message='終了🚀')
        auth = sign_result(result, key)
        assert verify_adopted_result(dict(result, auth=auth), key)
        assert not verify_adopted_result(dict(result, auth=auth, exit_code=0), key)
        proofs.append(dict(result=result, wire=canonical(result), key=key.decode(), auth=auth))

    allocation = receipt()
    record = dict(operation_id=identifier(3), status='interrupted', outcome='unknown',
                  request_digest=identities[0]['sha256'], message='中断🚀', exit_code=None)
    path = tmp_path / 'record.json'
    save(path, record)
    wire = path.read_bytes()
    save(path, json.loads(wire))
    assert path.read_bytes() == wire
    check_fixture('wire-parity-golden.json', dict(
        identities=identities, proofs=proofs,
        allocation=dict(receipt=allocation, wire=canonical(allocation, False),
                        sha256=allocation_usage.digest(allocation)),
        journal=dict(record=record, wire=wire.decode())))


def exchange(runner, path, body=None, expected=200):
    # Use the real request parser, dispatcher and response encoder. Only replace
    # the socket and HTTP header writer so the exact response bytes are visible.
    handler = Handler.__new__(Handler)
    handler.server = SimpleNamespace(runner=runner)
    handler.command = 'GET' if body is None else 'POST'
    handler.path = path
    data = json.dumps(body).encode()
    handler.headers = {'Authorization': 'Bearer ' + runner.token, 'Content-Length': str(len(data))}
    handler.rfile = io.BytesIO(data)
    handler.wfile = io.BytesIO()
    handler.log_request_line = Mock()
    handler.send_response = Mock()
    handler.send_header = Mock()
    handler.end_headers = Mock()
    handler.respond()
    result = handler.wfile.getvalue().decode()
    assert handler.send_response.call_args.args == (expected,), (path, result)
    return dict(path=path, status=expected, wire=result)


def guard_limits(root):
    # Exercise the Fraction -> JSON conversion at the real guard boundary (#1394).
    from pytest import MonkeyPatch

    current = root / 'cgroup' / 'sentry'
    current.mkdir(parents=True)
    for name, value in {'cpu.max': '200000 100000', 'memory.max': str(2 << 30),
                        'pids.max': 'max', 'memory.swap.max': 'max'}.items():
        (current / name).write_text(value)
    request = dict(action='limits', area_id=identifier(17), pod_uid=identifier(18),
                   container_id='a' * 64, epoch=1, image='runner', cpu=2,
                   memory_bytes=2 << 30, host_tasks=512, processes=128,
                   working_bytes=4096, temporary_bytes=4096)
    with MonkeyPatch.context() as patch:
        patch.setattr(node_guard, 'ROOT', root / 'guard')
        patch.setattr(node_guard, 'CGROUP_ROOT', current.parent)
        patch.setattr(node_guard, 'sentry_cgroup', lambda *args: current)
        patch.setattr(node_guard, 'validate', lambda *args: (
            'a' * 64, identifier(18), identifier(17), {'pid': 42}))
        patch.setattr(node_guard, 'binding', lambda *args, **kw: {})
        patch.setattr(os, 'statvfs', lambda path: SimpleNamespace(f_blocks=1, f_frsize=4096))
        patch.setattr(os, 'sysconf', lambda key: 4096)
        return node_guard.handle(request)


def make_runner(root):
    runner = Runner.__new__(Runner)
    runner.root = runner.allocations = root
    runner.token = 'fixture'
    runner.instance = identifier(16)
    runner.lock = RLock()
    runner.config = dict(runtime_class='runsc', image='runner', maximum_seconds=60)
    runner.verified = runner.python_verified = True
    runner.probe = {'resources': guard_limits(root)}
    runner.aggregate = SimpleNamespace(unsettled=set(), last_completed=42)
    allocation = receipt()
    allocation['digest'] = allocation_usage.digest(allocation)
    save(root / (allocation['allocation_id'] + '.json'), dict(receipt=allocation, runner_instance=runner.instance))
    runner.allocation_pending = [allocation['allocation_id']]
    runner.allocation_incomplete = []
    runner.confirm_allocation_instance = Mock()
    runner.execution_pods = SimpleNamespace(
        admitted=True, delete=lambda space: {'deleted': space == identifier(1)},
        config=dict(helper_image='helper@sha256:' + 'a' * 64, namespace='sandbox', preview_port=8080,
                    preview_namespace='app', preview_selector={'app.kubernetes.io/instance': 'test',
                                                               'app.kubernetes.io/component': 'preview'},
                    runtime_class='runsc', resolved_image_source='imageVolume',
                    proxy_namespace='app', proxy_selector={'app': 'proxy'}, proxy_endpoint='http://192.0.2.20:3128'))
    runner.proven = True
    runner.kube = Mock()
    runner.command, runner.environment = [], {}
    runner.external_agent_jobs = ExternalAgentJobs(runner, dict(
        image='worker@sha256:' + 'b' * 64, storage_class='csi',
        proxy_ip='192.0.2.20', proxy_port=3128))
    runner.external_agent_jobs.start = Mock()
    runner.task_pods = TaskPods(runner)
    return runner


def prepare_controller(runner, binding):
    controller = runner.task_pods.controller(binding)
    root = controller.backend.root
    scratch = root / 'scratch'
    scratch.mkdir()
    files = FileService(scratch, root / 'state')
    controller.file_operation = lambda action, body: getattr(files, action)(body)

    def ensure(settings):
        _, pod = execution_manifests(settings, controller.config)
        return controller._pod_receipt(pod['metadata']['name'], settings['image'])

    controller._ensure = ensure
    controller.backend.kube = Mock(return_value=SimpleNamespace(stdout=b'{"image_changed":false}'))
    controller.delete = lambda space, defer_storage: {'deleted': True}
    # Seed accepted commands so retries exercise admission and journal projection
    # without launching a Pod. Session commands are generated by the controller.
    submit = controller.submit_command

    def replay(request, **kwargs):
        operation = request['operation_id']
        path = controller._command_path(operation)
        if not path.exists():
            save(path, dict(operation_id=operation, scratch_space_id=request['scratch_space_id'],
                            run_id=request['run_id'], request_digest=request_identity(request),
                            kind=kwargs.get('kind', 'shell'), status='running', pod_uid=identifier(18),
                            background=request.get('background', False)))
        return submit(request, **kwargs)

    controller.submit_command = replay
    controller._get = Mock(return_value=None)
    controller.backend.ensure_v2_network_policy = Mock()
    controller._port_answers = lambda *args: controller._command_path(identifier(8)).exists()
    controller.stop_background = lambda operation: dict(operation_id=operation, status='stopped')
    controller.stop_run = lambda space, run, kinds: {'stopped': []}
    controller._start_python = lambda space, run, credential, **kw: dict(
        operation_id=identifier(19), scratch_space_id=space, run_id=run, socket_path='/tmp/p')
    controller._mcp_exec = Mock(return_value=SimpleNamespace(
        returncode=0, stdout=b'{"ready":true,"message":{"jsonrpc":"2.0","id":1,"result":{}}}'))
    controller._start_browser = Mock(return_value=dict(handover_port=8080, handover_token='fixture'))
    controller._browser_record = lambda run: {'run_id': run}
    controller._browser_exec = Mock(return_value=SimpleNamespace(
        returncode=0, stdout=b'{"content":[],"is_error":false,"storage_state":{"cookies":[],"origins":[]}}'))
    controller.stop_browser = controller.browser_state
    return controller


def test_server_requests_and_runner_responses(tmp_path, monkeypatch):
    from test_task_pod_service import live_pod

    monkeypatch.setattr('time.time', lambda: 1800000000)
    runner = make_runner(tmp_path)
    requests = json.loads((FIXTURES / 'server-requests.json').read_bytes())
    binding = requests[0]['body']['placement']
    assert binding['capacity']['cpu_millis'] == 1000
    controller = prepare_controller(runner, binding)
    responses = [exchange(runner, path) for path in (
        '/v1/health', '/v2/health', '/v3/health', '/v1/activity', '/v1/allocations/receipts')]
    for case in requests:
        path, body = case['path'], case['body']
        if path == '/v2/journal-eval/sessions':
            from control import ActivityAggregate
            monkeypatch.setattr('isolated_profiles.uuid.uuid4', lambda: UUID(int=31))
            runner.config.update(node_guard=['guard'], working_bytes=4096, output_bytes=1024)
            runner.aggregate = ActivityAggregate()
            runner.kube_json = Mock(return_value={'items': []})
            runner.require_disk = runner.start = Mock()
            runner.active = set()
        if path.endswith('/previews/start'):
            controller._get.return_value = dict(metadata=dict(uid=identifier(18)),
                                                status=dict(phase='Running', podIP='10.0.0.1'))
        if path.endswith('/layer/checkpoint'):
            controller._get.return_value = dict(status=dict(phase='Pending'), metadata=dict(labels={
                'aidash.run/task-layer': binding['layer_id'],
                'aidash.run/scratch-space': binding['scratch_space_id']}))
        if path.endswith('/layer/manifest'):
            archive = controller.backend.root.parent / 'checkpoints' / (body['stint_id'] + '.tar')
            with tarfile.open(archive, 'w') as tar:
                tar.addfile(tarfile.TarInfo('a'))
        if path.endswith('/layer/prune'):
            controller._get.return_value = None
            monkeypatch.setattr('layer_checkpoint.offline_operation',
                                lambda c, route, req: (runner.task_pods.staging(binding) / req['digest']).is_file())
        responses.append(exchange(runner, path, body))
        if path.endswith('/pods/ensure'):
            pod = live_pod(binding)
            pod['metadata']['uid'] = identifier(18)
            runner.task_pods.last_renewals = runner.task_pods.renewals({'items': [pod]})
            assert runner.task_pods.last_renewals['pods'][0]['ready']
            responses.append(exchange(runner, '/v3/task-pods/leases'))

    result = next(case for case in requests if case['path'].endswith('/commands/result'))
    journal = controller._command_path(identifier(3))
    record = json.loads(journal.read_bytes())
    for status, fields in [('completed', dict(exit_code=0, stdout='AP8=', stderr='', truncated=False)),
                           ('failed', dict(error_code='startup_failed', message='failed')),
                           ('timed_out', dict(stop_reason='timeout')),
                           ('interrupted', dict(outcome='unknown'))]:
        save(journal, dict(record, status=status, **fields))
        responses.append(exchange(runner, **result))
    for code in ('invalid_request', 'future_runner_error'):
        controller.command_result = Mock(side_effect=ExecutionPodError(code, 'example'))
        responses.append(exchange(runner, **result, expected=409))
    check_fixture('runner-responses.json', responses)


def test_permanent_control_routes(tmp_path):
    runner = make_runner(tmp_path)
    assert json.loads(exchange(runner, '/v1/health')['wire'])['verified']
    assert not json.loads(exchange(runner, '/v1/activity')['wire'])['busy']
    page = json.loads(exchange(runner, '/v1/allocations/receipts')['wire'])
    item, = page['receipts']
    uid = item['allocation_id']
    proof = dict(instance=page['instance'], digest=item['digest'])
    reply = exchange(runner, f'/v1/allocations/{uid}/ack', proof)
    assert json.loads(reply['wire']) == dict(proof, allocation_id=uid, acknowledged=True)
    assert not json.loads(exchange(runner, '/v1/allocations/receipts')['wire'])['receipts']
