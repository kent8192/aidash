"""Exercise the real HTTP service and journal with the cluster boundary replaced."""
import base64
import hashlib
from http.client import HTTPConnection
from http.server import ThreadingHTTPServer
import json
import threading
from types import SimpleNamespace
from unittest.mock import Mock
import uuid

import pytest

import test_serve
import profile_io as collector
import journal_access
from control import ActivityAggregate, Rejected, pre_cutover, save
from handler_fixture import Handler
from isolated_profiles import DRAIN_FIRST, JOBS, SESSIONS, document_command, result_digest


def identifier():
    return str(uuid.uuid4())


def encoded(data):
    return base64.b64encode(data).decode()


def payload(data, path='original'):
    return dict(operation_id=identifier(), seconds=10, usage_tenant='tenant',
                input=dict(path=path, size=len(data), digest=hashlib.sha256(data).hexdigest()),
                chunk=dict(data=encoded(data), offset=0))


@pytest.fixture
def service(tmp_path):
    runner = test_serve.ServeManifestTest().runner(tmp_path)
    runner.config.update(maximum_seconds=600, node_guard=['guard'], idle_seconds=30, namespace='fixture')
    runner.lock = threading.RLock()
    runner.active = set()
    runner.aggregate = ActivityAggregate()
    runner.instance, runner.token, runner.proven = identifier(), 'fixture', True
    runner.allocations = tmp_path / 'allocations'
    runner.allocations.mkdir()
    runner.require_disk = Mock()
    runner.kube_json = Mock(return_value={'items': []})
    runner.start = Mock()
    runner.begin_allocation_work = Mock()
    runner.allocation_harvested = Mock()
    runner.close_allocation = Mock()
    with ThreadingHTTPServer(('127.0.0.1', 0), Handler) as server:
        server.runner = runner
        thread = threading.Thread(target=server.serve_forever, args=(.01,))
        thread.start()

        def call(path, body=None, status=200):
            client = HTTPConnection(*server.server_address, timeout=5)
            try:
                client.request('GET' if body is None else 'POST', path,
                               None if body is None else json.dumps(body), {'Authorization': 'Bearer fixture'})
                response = client.getresponse()
                result = json.load(response)
                assert response.status == status, result
                return result
            finally:
                client.close()
        try:
            yield runner, call
        finally:
            server.shutdown()
            thread.join()


def worker(runner, op):
    manifest = runner.manifest(runner.get(op))
    runner.kube = Mock()
    runner.ensure_network_policy()
    deny = json.loads(runner.kube.call_args_list[0].args[1])['spec']
    assert deny['podSelector']['matchLabels'].items() <= manifest['metadata']['labels'].items()
    assert deny['ingress'] == deny['egress'] == []
    assert set(deny['policyTypes']) == {'Ingress', 'Egress'}
    spec = manifest['spec']
    assert not spec['hostNetwork'] and not spec['automountServiceAccountToken']
    execution = spec['containers'][0]
    security = execution['securityContext']
    assert security['runAsUser'] == security['runAsGroup'] == 10000
    assert security['readOnlyRootFilesystem'] and not security['allowPrivilegeEscalation']
    assert security['capabilities']['drop'] == ['ALL']
    assert not any('PROXY' in e['name'] for e in execution['env'])
    return execution, spec


def test_journal_session_refresh_proof_and_invalidation(service, tmp_path, monkeypatch):
    runner, call = service
    run = identifier()
    session = call(SESSIONS, dict(profile='journal_eval', run_id=run))
    path = SESSIONS + '/' + session.pop('session_id')
    query = path + '/query'
    pod = test_serve.pod(identifier())
    uid = pod['metadata']['uid']
    save(runner.allocations / (uid + '.json'), {'receipt': 'recorded'})
    runner.pod = Mock(return_value=pod)
    root = tmp_path / 'export'
    root.mkdir()
    monkeypatch.setattr(collector, 'JOURNAL', root)
    monkeypatch.setattr(journal_access, 'JOURNAL_PATH', root / 'journal.jsonl')

    def collect(_, args, data=None):
        if args[0] == 'prepared':
            return SimpleNamespace(stdout=b'{"digest":null}')
        if args[0] == 'write':
            assert args[1:3] == ['journal', 'journal.jsonl']
            journal_access.JOURNAL_PATH.write_bytes(data)
        if args[0] == 'journal-stage':
            collector.stage_journal(args[1], int(args[2]), data)
        if args[0] == 'journal-commit':
            collector.commit_journal(args[1], int(args[2]), args[3])
    runner.exec_collector = collect
    proof = dict(writer_frozen=False, pod_uid=uid, container_id='abc')

    def guard(record, action, **kwargs):
        if action == 'cell_status':
            return dict(status='completed', digest=record['digest'], exit_code=0,
                        stdout=encoded(str(journal_access.journal()[0]['seq']).encode()))
        return {'status': {'status': 'paused'}, 'freeze': proof,
                'terminate': {'termination_confirmed': True}}.get(action, {})
    runner.guard = guard
    for seq in (1, 2):
        request = dict(**session, **payload(json.dumps({'seq': seq}).encode(), 'journal.jsonl'),
                       epoch=seq, profile='journal_eval', code='journal()')
        op = request['operation_id']
        call(query, dict(request, run_id=identifier()), 409)
        call(query, dict(request, egress={}), 400)
        assert call(query, request)['status'] == 'accepted'
        assert call('/v1/activity')['busy']
        execution, _ = worker(runner, op)
        assert {'/work', '/journal'} <= {m['mountPath'] for m in execution['volumeMounts']}
        assert all(m['readOnly'] for m in execution['volumeMounts'])
        if seq == 1:
            pod['metadata']['annotations'] = {'aidash/digest': runner.get(op)['wire_digest']}
            with pytest.raises(RuntimeError, match='freeze unconfirmed'):
                runner._reconcile_python_once(op)
            assert 'stdout' not in call(query, request)
            proof['writer_frozen'] = True
            original = guard(runner.get(op), 'cell_status')
            changed = dict(original, stdout=encoded(b'changed'))
            runner.guard = Mock(side_effect=[{}, original, proof, changed])
            with pytest.raises(RuntimeError, match='result verification failed'):
                runner._reconcile_python_once(op)
            assert 'stdout' not in call(query, request)
            runner.guard = guard
        runner._reconcile_python_once(op)
        result = call(query, request)
        assert result['writer_frozen'] and len(result['result_digest']) == 64
        assert base64.b64decode(result['stdout']) == str(seq).encode()
        assert not call('/v1/activity')['busy']
        call('/v1/operations/' + op, status=404)
        assert call(path)['live']
        assert call(query, {k: v for k, v in request.items() if k != 'chunk'}) == result
        if seq == 1:
            ack = dict(operation_id=op, result_digest=result['result_digest'])
            call(path + '/ack', dict(ack, result_digest='bad'), 409)
            assert call(path + '/ack', ack)['acknowledged']
            assert call(path + '/ack', ack)['acknowledged']
    runner.update(op, stdout='YmFk')
    call(query, request, 409)
    runner.proven = False
    assert call(path + '/stop', session)['termination_confirmed']
    call(query, request, 409)


def job():
    return dict(**payload(b'book'), profile='document', operation=dict(kind='extract', mode='all'),
                disk_bytes=65536, output_bytes=4096)


@pytest.mark.parametrize('change', [
    dict(code='sh'), dict(operation={'kind': 'shell'}), dict(seconds=601),
    dict(output_bytes=0), dict(disk_bytes=1 << 26), dict(operation=dict(kind='extract', mode=';ls')),
    dict(operation=dict(kind='documents', action='read', output='../escape.txt')),
    dict(operation=dict(kind='render', page=True, options={})),
])
def test_invalid_document_never_starts(service, change):
    runner, call = service
    call(JOBS, dict(job(), **change), 400)
    assert not call('/v1/activity')['busy']
    runner.start.assert_not_called()


def test_document_command_allowlist():
    for operation, script in [
        (dict(kind='extract', mode='count'), 'extract'),
        (dict(kind='render_office', page=1, options={}, format='docx'), 'render_office'),
        (dict(kind='documents', action='create', output='report.pdf'), 'documents'),
    ]:
        argv, _ = document_command(operation)
        assert argv[1:3] == ['-I', '/opt/aidash/' + script + '.py']
        assert '-c' not in argv
    render_argv, render_outputs = document_command(dict(kind='render', page=2, options={'visual': {'sheet': 'S1'}}))
    assert render_argv[:3] == ['/opt/aidash/aidash-sandbox-tools', 'render', '2']
    assert len(render_argv) == 4 and render_outputs == ['page.png']
    assert '-c' not in render_argv


def test_document_render_job_uses_sandbox_tools_through_ack(service):
    import hashlib

    runner, call = service
    pdf = b'%PDF-1.4\n'
    body = dict(
        job(),
        input=dict(path='original', size=len(pdf), digest=hashlib.sha256(pdf).hexdigest()),
        operation=dict(kind='render', page=1, options={'text_only': False}),
        output_bytes=4096,
    )
    op = body['operation_id']
    path = JOBS + '/' + op
    assert call(JOBS, dict(body, chunk=dict(data=encoded(pdf), offset=0)))['status'] == 'accepted'
    execution, _ = worker(runner, op)
    assert execution['command'][:5] == [
        'python', '-I', '/opt/aidash/isolated_worker.py', 'document', '/opt/aidash/aidash-sandbox-tools',
    ]
    assert execution['command'][5:7] == ['render', '1']
    assert '/opt/aidash/render.py' not in execution['command']
    pod = test_serve.pod(identifier())
    pod['metadata']['annotations'] = {'aidash/digest': runner.get(op)['wire_digest']}
    pod['status']['containerStatuses'][0]['state'] = {'terminated': {'exitCode': 0}}
    runner.pod = Mock(return_value=pod)
    runner.update(op, executed=True, status='running', container_id='abc', started_at=1, stdout='')
    runner.guard = Mock(return_value={'termination_confirmed': True})
    runner.exec_collector = Mock(side_effect=[
        SimpleNamespace(stdout=b'{"stdout":"eyJzdGF0ZSI6Im9rIn0=","truncated":false}'),
        SimpleNamespace(stdout=b'\x89PNG', returncode=0),
    ])
    runner._reconcile_shell_once(op)
    result = call(path)
    assert result['termination_confirmed'] is True
    assert [f['path'] for f in result['files']] == ['page.png']
    assert call(path + '/ack', dict(result_digest=result['result_digest'])) == {'acknowledged': True}


@pytest.mark.parametrize('limit', [3, 4096])
def test_document_staging_guard_and_cleanup(service, limit):
    runner, call = service
    body = dict(job(), output_bytes=limit)
    op = body['operation_id']
    path = JOBS + '/' + op
    output = path + '/files/extracted.txt'
    assert call(JOBS, dict(body, chunk=dict(data=encoded(b'bo'), offset=0)))['status'] == 'awaiting_files'
    assert call(JOBS, dict(body, chunk=dict(data=encoded(b'ok'), offset=2)))['status'] == 'accepted'
    runner.aggregate = ActivityAggregate()
    runner.recover(resume=False)
    assert call('/v1/activity')['counts']['runner'] == 1
    execution, spec = worker(runner, op)
    assert '/opt/aidash/extract.py' in execution['command'] and '/bin/sh' not in execution['command']
    # The collector answers /health on the Pod's shared port 7070 and fails it at
    # the deadline or on cancellation; this liveness probe is what stops the worker.
    for probe in ('livenessProbe', 'startupProbe'):
        assert execution[probe]['httpGet'] == {'path': '/health', 'port': 7070}
    assert execution['livenessProbe']['failureThreshold'] == 1
    assert next(m for m in execution['volumeMounts'] if m['mountPath'] == '/references')['readOnly']
    assert next(v for v in spec['volumes'] if v['name'] == 'work')['emptyDir']['sizeLimit'] == '65536'
    assert {'name': 'AIDASH_OUTPUT_BYTES', 'value': str(limit)} in spec['containers'][1]['env']
    pod = test_serve.pod(identifier())
    pod['metadata']['annotations'] = {'aidash/digest': runner.get(op)['wire_digest']}
    pod['status']['containerStatuses'][0]['state'] = {'terminated': {'exitCode': 0}}
    runner.pod = Mock(return_value=pod)
    runner.update(op, executed=True, status='running', container_id='abc', started_at=1, stdout='cHJldmlldw==')
    runner.guard = Mock(return_value={'termination_confirmed': False})
    runner.exec_collector = Mock()
    with pytest.raises(RuntimeError, match='termination unconfirmed'):
        runner._reconcile_shell_once(op)
    runner.exec_collector.assert_not_called()
    assert 'stdout' not in call(path)
    call(output, status=409)
    call(path + '/ack', {}, 409)
    assert call('/v1/activity')['busy']
    runner.guard.return_value = {'termination_confirmed': True}
    runner.exec_collector.side_effect = [SimpleNamespace(stdout=b'{"stdout":"b2s=","truncated":false}'),
                                        SimpleNamespace(stdout=b'text', returncode=0),
                                        SimpleNamespace(stdout=b'', returncode=1)]
    runner._reconcile_shell_once(op)
    result = call(path)
    assert result['termination_confirmed']
    assert not call('/v1/activity')['busy']
    if limit < 4:
        assert result['status'] == 'failed' and result['error']['code'] == 'OUTPUT_LIMIT'
        call(output, status=404)
    else:
        assert result['status'] == 'completed'
        assert base64.b64decode(call(output + '?offset=1')['data']) == b'ext'
    call(path + '/ack', {'result_digest': 'wrong'}, 409)
    ack = dict(result_digest=result['result_digest'])
    assert call(path + '/ack', ack)['acknowledged']
    assert call(path + '/ack', ack)['acknowledged']
    assert not (runner.root / (op + '.files')).exists()
    call(output, status=404)


def test_corrupt_upload_never_runs_or_pins_activity(service):
    runner, call = service
    body = job()
    body['input']['digest'] = '0' * 64
    call(JOBS, body, 409)
    assert not call('/v1/activity')['busy']
    runner.start.assert_not_called()


def test_cancel_partial_document_before_start(service):
    runner, call = service
    limits = call(JOBS + '/limits')
    body = dict(job(), **limits, seconds=18900, operation=dict(kind='extract', mode=18870),
                chunk=dict(data=encoded(b'bo'), offset=0))
    assert call(JOBS, body)['status'] == 'awaiting_files'
    path = JOBS + '/' + body['operation_id']
    receipt = call(path + '/cancel', {})
    assert receipt['termination_confirmed'] and receipt['status'] == 'cancelled'
    assert call(path + '/ack', dict(result_digest=receipt['result_digest']))['acknowledged']
    runner.start.assert_not_called()


def test_retired_routes_cannot_create_or_stop_work(service):
    runner, call = service
    for prefix in ('/v1/operations', '/v1/sessions'):
        call(prefix, {}, status=404)
        call(prefix + '/' + identifier(), status=404)
        for action in ('cancel', 'ack', 'stop', 'start'):
            call(prefix + '/' + identifier() + '/' + action, {}, status=404)
    runner.start.assert_not_called()
    assert not list(runner.operation_files())


def test_document_listener_publishes_only_after_listen(monkeypatch):
    import socket
    import tempfile
    from pathlib import Path

    with tempfile.TemporaryDirectory(dir='/tmp') as root:
        directory = Path(root)
        endpoint = directory / 'output.sock'
        activate = collector.OutputServer.server_activate

        def before_listen(server):
            assert not endpoint.exists()
            activate(server)

        monkeypatch.setattr(collector.OutputServer, 'server_activate', before_listen)
        with collector.document_listener(directory), socket.socket(socket.AF_UNIX) as client:
            client.settimeout(1)
            client.connect(str(endpoint))


def test_held_journal_stop_releases_the_runner_lock(service):
    runner, call = service
    stops = {}
    for name in ('held', 'other'):
        binding = call(SESSIONS, dict(profile='journal_eval', run_id=identifier()))
        op = identifier()
        save(runner.path(op), dict(operation_id=op, status='completed', writer_frozen=True))
        save(runner.root / ('session-' + binding['session_id'] + '.json'), dict(operation_id=op, status='idle'))
        stops[name] = (op, SESSIONS + '/' + binding.pop('session_id') + '/stop', binding)
    held, release = threading.Event(), threading.Event()

    def guard(record, action, **kwargs):
        assert action == 'terminate'
        if record['operation_id'] == stops['held'][0]:
            held.set()
            assert release.wait(5)
        return {'termination_confirmed': True}
    runner.guard = guard
    replies = []
    _, path, body = stops['held']
    stopping = threading.Thread(target=lambda: replies.append(call(path, body)))
    stopping.start()
    try:
        assert held.wait(5)
        # The node-guard RPC is in flight: the Runner lock stays available.
        assert runner.lock.acquire(timeout=1)
        runner.lock.release()
        assert not call('/v1/activity')['busy']
        _, path, body = stops['other']
        assert call(path, body)['termination_confirmed']
        assert not replies
    finally:
        release.set()
        stopping.join()
    assert replies[0]['termination_confirmed']


@pytest.mark.parametrize('frozen,stopped,shown', [
    (False, True, True), (True, False, True), (False, False, False)])
def test_stopped_journal_evaluation_reports_its_diagnostic(frozen, stopped, shown):
    from isolated_profiles import receipt, result_digest
    record = dict(profile='journal_eval', operation_id=identifier(), digest='d', status='uncertain',
                  stdout=encoded(b'partial'), truncated=False, files=[], writer_frozen=frozen,
                  termination_confirmed=stopped,
                  error={'code': 'SESSION_LOST', 'message': 'interpreter lost'})
    record['result_digest'] = result_digest(record)
    reply = receipt(record)
    assert reply['result_digest'] == record['result_digest']
    if shown:
        assert reply['error']['code'] == 'SESSION_LOST'
        assert base64.b64decode(reply['stdout']) == b'partial'
    else:
        assert 'stdout' not in reply and reply.get('error') is None


def committed(body):
    """The intent the server persists before sending: no chunk, no tenant."""
    return {key: value for key, value in body.items() if key != 'chunk'} | {'usage_tenant': ''}


def test_cancel_settles_an_intent_that_never_arrived(service):
    runner, call = service
    body = dict(job(), chunk=dict(data=encoded(b'book'), offset=0))
    op = body['operation_id']
    path = JOBS + '/' + op
    call(path + '/cancel', {}, 404)
    # Another Runner instance's journal says nothing about the operation.
    call(path + '/cancel', dict(instance=identifier(), job=committed(body)), 404)
    # A malformed refusal records nothing: a partial body, another operation's
    # intent, an intent of another profile or an unexpected field.
    for malformed in (dict(instance=runner.instance), dict(job=committed(body)),
                      dict(instance=runner.instance, job=dict(committed(body), operation_id=identifier())),
                      dict(instance=runner.instance, job=dict(committed(body), profile='journal_eval')),
                      dict(instance=runner.instance, job=committed(body), extra=True)):
        call(path + '/cancel', malformed, 400)
    assert not runner.path(op).exists()
    refusal = dict(instance=runner.instance, job=committed(body))
    receipt = call(path + '/cancel', refusal)
    assert receipt['status'] == 'cancelled' and receipt['termination_confirmed']
    assert len(receipt['result_digest']) == 64
    assert call(path + '/cancel', refusal) == receipt
    assert not call('/v1/activity')['busy']
    # The refusal is this Runner's own record, so its next start does not wait for a drain.
    assert not pre_cutover(json.loads(runner.path(op).read_bytes()))
    # The delayed submission of the same intent is answered, never started.
    assert call(JOBS, body) == receipt
    call(JOBS, dict(body, seconds=11), 409)
    runner.start.assert_not_called()
    assert call(path + '/ack', dict(result_digest=receipt['result_digest']))['acknowledged']
    assert call(JOBS, body)['acknowledged']
    runner.start.assert_not_called()


def test_cancel_of_a_received_job_follows_its_record(service):
    runner, call = service
    body = dict(job(), chunk=dict(data=encoded(b'bo'), offset=0))
    assert call(JOBS, body)['status'] == 'awaiting_files'
    path = JOBS + '/' + body['operation_id']
    receipt = call(path + '/cancel', dict(instance=runner.instance, job=committed(body)))
    assert receipt['status'] == 'cancelled' and 'refused_intent' not in runner.get(body['operation_id'])
    runner.start.assert_not_called()


def test_one_shot_document_record_goes_after_acknowledgement(service):
    runner, call = service
    call(JOBS, dict(job(), release_on_ack=False), 400)
    body = dict(job(), release_on_ack=True, chunk=dict(data=encoded(b'bo'), offset=0))
    op = body['operation_id']
    assert call(JOBS, body)['status'] == 'awaiting_files'
    assert runner.get(op)['release_on_ack'] is True
    path = JOBS + '/' + op
    receipt = call(path + '/cancel', {})
    assert call(path + '/ack', dict(result_digest=receipt['result_digest']))['acknowledged']
    assert not runner.path(op).exists()
    # A Reference job without the flag keeps its record for retried acknowledgements.
    kept = dict(job(), chunk=dict(data=encoded(b'bo'), offset=0))
    assert call(JOBS, kept)['status'] == 'awaiting_files'
    path = JOBS + '/' + kept['operation_id']
    receipt = call(path + '/cancel', {})
    assert call(path + '/ack', dict(result_digest=receipt['result_digest']))['acknowledged']
    assert call(path + '/ack', dict(result_digest=receipt['result_digest']))['acknowledged']
    assert runner.path(kept['operation_id']).exists()


def test_routes_wait_while_pre_cutover_work_is_undrained(service):
    runner, call = service
    op, sid = identifier(), identifier()
    # A finished pre-cutover Document job whose output is still in the old sidecar.
    record = dict(operation_id=op, profile='document', digest='a' * 64, status='completed', executed=True,
                  termination_confirmed=True, writer_frozen=True, output_harvested=False, stdout='',
                  truncated=False, files=[], error=None)
    record['result_digest'] = result_digest(record)
    save(runner.path(op), record)
    save(runner.root / ('journal-' + sid + '.binding'), dict(session_id=sid, run_id=identifier(),
                                                            instance=runner.instance))
    before = sorted((path.name, path.read_bytes()) for path in runner.root.iterdir() if path.is_file())
    runner.cutover_pending = [op + '.json']
    for method in ('cancel', 'acknowledge', 'stop_session', 'session', 'exec_collector', 'guard'):
        setattr(runner, method, Mock(side_effect=AssertionError(method + ' reached pre-cutover work')))
    path = JOBS + '/' + op
    for route, body in [(path, None), (path + '/ack', dict(result_digest=record['result_digest'])), (path + '/cancel', {}),
                        (path + '/cancel', dict(instance=runner.instance, job=job())),
                        (path + '/files/out.txt', None), (JOBS, job()),
                        (SESSIONS + '/' + sid, None),
                        (SESSIONS + '/' + sid + '/stop', dict(run_id=identifier(), instance=runner.instance))]:
        reply = call(route, body, 503)
        assert reply['message'] == DRAIN_FIRST
    assert sorted((path.name, path.read_bytes()) for path in runner.root.iterdir() if path.is_file()) == before
    runner.cutover_pending = ()
    assert call(path)['status'] == 'completed'


def test_an_abandoned_upload_is_cancelled_and_its_input_dropped(service):
    runner, call = service
    body = job()
    path = JOBS + '/' + body['operation_id']
    assert call(JOBS, dict(body, chunk=dict(data=encoded(b'bo'), offset=0)))['status'] == 'awaiting_files'
    assert (runner.root / (body['operation_id'] + '.inputs')).exists()
    runner.aggregate = ActivityAggregate()
    runner.recover(resume=False)
    assert call('/v1/activity')['busy']
    call(path + '/cancel', dict(reason='gone'), 400)
    receipt = call(path + '/cancel', {})
    assert receipt['status'] == 'cancelled' and receipt['termination_confirmed']
    assert not (runner.root / (body['operation_id'] + '.inputs')).exists()
    assert not call('/v1/activity')['busy']
    # The rest of the upload gets the cancelled outcome and can no longer start it.
    assert call(JOBS, dict(body, chunk=dict(data=encoded(b'ok'), offset=2)))['status'] == 'cancelled'
    assert not (runner.root / (body['operation_id'] + '.inputs')).exists()
    runner.start.assert_not_called()
    assert call(path + '/ack', dict(result_digest=receipt['result_digest']))['acknowledged']
    call(JOBS + '/' + identifier() + '/cancel', {}, 404)


def test_a_retried_acknowledgement_of_recovered_output_succeeds(service):
    runner, call = service
    op = identifier()
    record = dict(operation_id=op, profile='document', digest='d', status='uncertain', executed=True,
                  termination_confirmed=True, writer_frozen=False, output_harvested=True,
                  stdout=encoded(b'partial'), truncated=True, files=[], displays=[], error=None)
    record['result_digest'] = result_digest(record)
    save(runner.path(op), record)
    ack = dict(result_digest=record['result_digest'])
    assert call(JOBS + '/' + op + '/ack', ack)['acknowledged']
    # The first reply was lost: the retry is confirmed, not refused.
    assert call(JOBS + '/' + op + '/ack', ack)['acknowledged']
    call(JOBS + '/' + op + '/ack', dict(result_digest='0' * 64), 409)


def test_an_original_larger_than_the_working_quota_is_staged_on_disk(service):
    runner, call = service
    runner.config['working_bytes'] = 3
    body = dict(job(), disk_bytes=3)
    assert body['input']['size'] > runner.config['working_bytes']
    assert call(JOBS, body)['status'] == 'accepted'
    # Staging is bounded by the node disk instead, chunk by chunk.
    runner.require_disk.assert_called_with(len(b'book'))
    call(JOBS, dict(job(), disk_bytes=4), 400)
    full = dict(job(), disk_bytes=3)
    runner.require_disk.side_effect = [None, Rejected(507, 'runner_disk_full')]
    call(JOBS, full, 507)
    assert not runner.path(full['operation_id']).exists() or runner.get(full['operation_id'])['status'] != 'accepted'


@pytest.mark.parametrize('legacy, message', [
    # Stopped and acknowledged on the previous Runner, or an undelivered-cancel refusal.
    (dict(status='completed', executed=True, termination_confirmed=True, acknowledged=True,
          request={}), 'operation unavailable'),
    (dict(status='cancelled', executed=False, termination_confirmed=True, request={}), 'operation unavailable'),
    # Not drained: still running, or finished but never acknowledged.
    (dict(status='running', executed=True, termination_confirmed=False, request={'kind': 'shell'}),
     'unknown document job'),
    (dict(status='completed', executed=True, termination_confirmed=True, request={'kind': 'shell'}),
     'unknown document job'),
])
def test_a_drained_legacy_operation_reads_as_absent(service, legacy, message):
    runner, call = service
    op = identifier()
    save(runner.path(op), dict(legacy, operation_id=op))
    for route, body in [(JOBS + '/' + op, None), (JOBS + '/' + op + '/cancel', {})]:
        assert call(route, body, 404)['message'] == message
    # This Runner's own records never read as drained legacy work.
    assert not runner.drained_legacy(dict(legacy, operation_id=op, sidecar='aidash-profile-io/1'))
    call(JOBS + '/' + identifier(), None, 404)
