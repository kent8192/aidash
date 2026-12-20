from task_pod_fixtures import runner_for_controller, task_body, task_route
import json
import tempfile
from pathlib import Path
from unittest.mock import Mock, patch
import pytest

from execution_pod import ExecutionPodController


def test_image_proxy_is_not_inherited_without_process_credential(tmp_path, monkeypatch):
    from pod_base import image_environment, save_image_environment
    root = tmp_path / 'rootfs'
    root.mkdir()
    save_image_environment(tmp_path, {'PATH': '/bin', 'HTTPS_PROXY': 'http://old:secret@proxy'})
    monkeypatch.delenv('HTTPS_PROXY', raising=False)
    assert 'HTTPS_PROXY' not in image_environment(str(root))


def test_process_proxy_also_reaches_node_fetch(tmp_path, monkeypatch):
    # Node's built-in fetch, which corepack uses, ignores the proxy variables
    # unless asked to read them (#845).
    from pod_base import image_environment, save_image_environment
    root = tmp_path / 'rootfs'
    root.mkdir()
    save_image_environment(tmp_path, {'PATH': '/bin', 'NODE_USE_ENV_PROXY': '0'})
    monkeypatch.setenv('HTTPS_PROXY', 'http://aidash:run@proxy:8888')
    environment = image_environment(str(root))
    assert environment['HTTPS_PROXY'] == 'http://aidash:run@proxy:8888'
    assert environment['NODE_USE_ENV_PROXY'] == '1'
    monkeypatch.delenv('HTTPS_PROXY')
    assert 'NODE_USE_ENV_PROXY' not in image_environment(str(root))


def test_credential_is_sent_on_stdin_not_command_arguments_or_journal(tmp_path):
    from types import SimpleNamespace
    operation = '00000000-0000-4000-8000-000000000001'
    backend = SimpleNamespace(root=tmp_path, command=['kubectl'], environment={}, kube=Mock())
    controller = ExecutionPodController(backend, {}, admitted=True)
    record = {'operation_id': operation, 'scratch_space_id': 's', 'run_id': 'r', 'pod': 'pod',
              'pod_uid': 'uid', 'docker_enabled': False, 'background': False, 'timeout_seconds': 5,
              'cwd': '.', 'code': 'true', 'status': 'queued', 'kind': 'shell', 'proxy_credential_given': True}
    controller._command_path(operation).write_text(json.dumps(record))
    controller.process_proxies[operation] = 'http://aidash:secret@proxy:8080'
    controller._await_normal_result = Mock(return_value={
        'operation_id': operation, 'run_id': 'r', 'status': 'completed', 'exit_code': 0})
    transport = {'exit_code': 0, 'transport_timed_out': False,
                 'output': {'stdout': '', 'stderr': '', 'truncated': False}}
    with patch('execution_pod.drain_process', return_value=transport) as execute:
        controller._execute_command(operation)
    assert b'secret' in execute.call_args.kwargs['input_data']
    assert 'secret' not in repr(execute.call_args.args[0])
    assert 'secret' not in controller._command_path(operation).read_text()
    assert not controller.process_proxies

    proof_key = controller._read_command(operation)['result_proof_key']
    assert proof_key.encode() in execute.call_args.kwargs['input_data']
    assert proof_key not in execute.call_args.args[0]
    assert proof_key not in json.dumps(controller.command_result(operation))


def test_stop_run_stops_only_active_processes_of_that_run():
    with tempfile.TemporaryDirectory() as directory:
        backend = Mock(root=Path(directory))
        controller = ExecutionPodController(backend, {}, admitted=True)
        records = [
            ('00000000-0000-4000-8000-000000000001', 'run', False, 'running'),
            ('00000000-0000-4000-8000-000000000002', 'run', True, 'running'),
            ('00000000-0000-4000-8000-000000000003', 'other', True, 'running'),
            ('00000000-0000-4000-8000-000000000004', 'run', True, 'completed'),
        ]
        for operation, run, background, status in records:
            controller._command_path(operation).write_text(json.dumps({
                'operation_id': operation, 'scratch_space_id': 'space', 'run_id': run,
                'background': background, 'status': status,
            }))
        stopped = []
        def stop(operation, *, reason):
            stopped.append(operation)
            controller._update_command(operation, status='stopped', stop_reason=reason)
        controller._stop_command = stop
        assert controller.stop_run('space', 'run') == {'stopped': sorted(stopped)}
        assert set(stopped) == {records[0][0], records[1][0]}
        assert controller.stop_run('space', 'run') == {'stopped': []}


def test_stop_run_waits_until_signalled_process_finishes(tmp_path):
    import threading
    import time
    from types import SimpleNamespace
    operation = '00000000-0000-4000-8000-000000000001'
    controller = ExecutionPodController(SimpleNamespace(root=tmp_path), {}, admitted=True)
    controller._command_path(operation).write_text(json.dumps({'operation_id': operation,
        'scratch_space_id': 's', 'run_id': 'r', 'status': 'running', 'background': True}))
    def stop(op, *, reason):
        def finish():
            time.sleep(.1)
            controller._update_command(op, status='stopped', stop_reason=reason)
        threading.Thread(target=finish, daemon=True).start()
        return {'status': 'stopping'}
    controller._stop_command = stop
    assert controller.stop_run('s', 'r') == {'stopped': [operation]}
    assert controller._read_command(operation)['status'] == 'stopped'


def test_stop_run_also_stops_an_interrupted_unconfirmed_supervisor(tmp_path):
    from types import SimpleNamespace
    operation = '00000000-0000-4000-8000-000000000001'
    alive = [True]
    def kube(args, **kwargs):
        if 'stop' in args:
            alive[0] = False
            return SimpleNamespace(returncode=0, stdout=b'')
        if 'running' in args:
            return SimpleNamespace(returncode=0, stdout=json.dumps({'running': alive[0]}).encode())
        raise AssertionError(args)
    controller = ExecutionPodController(SimpleNamespace(root=tmp_path, kube=kube), {}, admitted=True)
    controller._get = Mock(return_value={'metadata': {'uid': 'uid'}, 'status': {'phase': 'Running'}})
    controller._command_path(operation).write_text(json.dumps({'operation_id': operation,
        'scratch_space_id': 's', 'run_id': 'r', 'status': 'interrupted', 'background': True,
        'docker_enabled': False, 'pod': 'pod', 'pod_uid': 'uid', 'stop_pending': True, 'terminal_at': 1}))
    assert controller.stop_run('s', 'r') == {'stopped': [operation]}
    assert alive[0] is False


def test_python_start_reports_missing_image_interpreter(tmp_path):
    from types import SimpleNamespace
    import pytest
    from execution_pod import ExecutionPodError
    backend = SimpleNamespace(root=tmp_path, kube=Mock(return_value=SimpleNamespace(
        returncode=0, stdout=b'{"available":false}')))
    controller = ExecutionPodController(backend, {}, admitted=True)
    controller._get = Mock(return_value={'metadata': {'uid': 'uid'}, 'status': {'phase': 'Running'},
        'spec': {'containers': [{'name': 'execution', 'securityContext': {}}]}})
    controller.submit_command = Mock()
    with pytest.raises(ExecutionPodError) as failure:
        controller.start_python('s', 'r', 'secret')
    assert failure.value.code == 'python_unavailable'
    assert 'apt-get install -y python3' in failure.value.message
    controller.submit_command.assert_not_called()


def test_python_start_uses_image_interpreter_and_passes_run_credential(tmp_path):
    from types import SimpleNamespace
    backend = SimpleNamespace(root=tmp_path, kube=Mock(return_value=SimpleNamespace(
        returncode=0, stdout=b'{"available":true}')))
    controller = ExecutionPodController(backend, {}, admitted=True)
    controller._get = Mock(return_value={'metadata': {'uid': 'uid'}, 'status': {'phase': 'Running'},
        'spec': {'containers': [{'name': 'execution', 'securityContext': {}}]}})
    controller.submit_command = Mock(return_value={'status': 'queued'})
    session = controller.start_python('s', 'r', 'run-token')
    request = controller.submit_command.call_args.args[0]
    import shlex
    command = shlex.split(request['code'])
    assert command[:4] == ['exec', 'python3', '-I', '-c']
    assert command[5:] == ['serve', session['socket_path']]
    assert request['proxy_credential'] == 'run-token'
    assert 'run-token' not in controller._python_session_path('s', 'r').read_text()
    assert session['run_id'] == 'r'


def test_background_log_route_reads_tail_and_preserves_finished_output(tmp_path):
    import base64
    import http.client
    import threading
    from http.server import ThreadingHTTPServer
    from types import SimpleNamespace
    from handler_fixture import Handler
    from sandbox_v2 import operation_output
    operation = '00000000-0000-4000-8000-000000000001'
    (tmp_path / (operation + '.stdout')).write_bytes(b'0123456789')
    def kube(args, **kwargs):
        if 'output' in args:
            result = operation_output(operation, args[-3], None if args[-2] == 'tail' else int(args[-2]),
                                      int(args[-1]), directory=tmp_path)
            return SimpleNamespace(returncode=0, stdout=json.dumps(result).encode())
        if 'forget' in args:
            (tmp_path / (operation + '.stdout')).unlink(missing_ok=True)
        return SimpleNamespace(returncode=0, stdout=b'')
    controller = ExecutionPodController(SimpleNamespace(root=tmp_path, kube=kube), {}, admitted=True)
    record = {'operation_id': operation, 'scratch_space_id': 's', 'run_id': 'r', 'pod': 'pod',
              'status': 'running', 'background': True}
    controller._command_path(operation).write_text(json.dumps(record))
    controller._finish_command(record, {'status': 'completed', 'exit_code': 0},
                               {'stdout': '', 'stderr': '', 'truncated': False})
    server = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
    server.runner = runner_for_controller(controller)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        conn = http.client.HTTPConnection('127.0.0.1', server.server_port)
        conn.request('POST', task_route('background/log'), json.dumps(task_body({'operation_id': operation,
                     'stream': 'stdout', 'limit': 4})), {'Authorization': 'Bearer ' + 'x' * 32})
        response = conn.getresponse()
        body = json.loads(response.read())
        assert response.status == 200
        assert base64.b64decode(body['data']) == b'6789'
        assert (body['next_offset'], body['size'], body['eof']) == (10, 10, True)
        conn.close()
    finally:
        server.shutdown()
        server.server_close()
        thread.join()


def test_file_read_http_route_returns_bounded_bytes(tmp_path):
    import base64
    import http.client
    import threading
    from http.server import ThreadingHTTPServer
    from types import SimpleNamespace
    from handler_fixture import Handler
    from files_v2 import FileService
    root = tmp_path / 'scratch'
    root.mkdir()
    (root / 'file').write_bytes(b'abcdef')
    service = FileService(root, tmp_path / 'state')
    def kube(args, data=None, **kwargs):
        result = service.read(json.loads(data))
        return SimpleNamespace(returncode=0, stdout=json.dumps({'result': result}).encode())
    backend = SimpleNamespace(root=tmp_path, kube=kube)
    controller = ExecutionPodController(backend, {}, admitted=True)
    controller._get = Mock(return_value={'metadata': {'uid': 'uid'}, 'status': {'phase': 'Running'}})
    controller._admitted_uid = Mock(return_value='uid')
    server = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
    server.runner = runner_for_controller(controller)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        conn = http.client.HTTPConnection('127.0.0.1', server.server_port)
        conn.request('POST', task_route('files/read'), json.dumps(task_body({'scratch_space_id': 's', 'path': 'file',
                     'offset': 2, 'limit': 3})), {'Authorization': 'Bearer ' + 'x' * 32})
        response = conn.getresponse()
        body = json.loads(response.read())
        assert response.status == 200
        assert base64.b64decode(body['data']) == b'cde'
        assert body['size'] == 6
        conn.close()
    finally:
        server.shutdown()
        server.server_close()
        thread.join()


def preview_controller(tmp_path, answers):
    """A controller whose port probes answer `answers(host, submitted)`."""
    from types import SimpleNamespace
    probes = []
    def kube(args, **kwargs):
        assert 'port-check' in args, args
        host = args[-1]
        probes.append((host, controller.submit_command.called))
        ready = answers(host, controller.submit_command.called)
        return SimpleNamespace(returncode=0, stdout=json.dumps({'ready': ready}).encode())
    controller = ExecutionPodController(SimpleNamespace(root=tmp_path, kube=kube), {'preview_port': 8080},
                                        admitted=True)
    controller._get = Mock(return_value={'metadata': {'uid': 'uid'}, 'status': {'phase': 'Running',
                              'podIP': '10.2.3.4'}})
    controller.submit_command = Mock(return_value={'status': 'queued'})
    controller.command_result = Mock(return_value={'status': 'running'})
    controller._read_command = Mock(return_value={'pod_uid': 'uid'})
    return controller, probes


def test_preview_refuses_a_port_another_process_already_serves(tmp_path):
    from execution_pod import ExecutionPodError
    controller, _ = preview_controller(tmp_path, lambda host, submitted: host == '127.0.0.1')
    request = {'operation_id': '00000000-0000-4000-8000-000000000001', 'scratch_space_id': 's',
               'run_id': 'r', 'code': 'serve', 'port': 8080}
    with pytest.raises(ExecutionPodError) as refused:
        controller.start_preview(request)
    assert refused.value.code == 'preview_start_failed'
    assert 'already serving' in refused.value.message
    controller.submit_command.assert_not_called()


def test_preview_readiness_probes_the_pod_address_not_loopback(tmp_path):
    controller, probes = preview_controller(tmp_path, lambda host, submitted: submitted and host == '10.2.3.4')
    request = {'operation_id': '00000000-0000-4000-8000-000000000001', 'scratch_space_id': 's',
               'run_id': 'r', 'code': 'serve', 'port': 8080}
    assert controller.start_preview(request)['address'] == '10.2.3.4:8080'
    assert [host for host, submitted in probes if submitted] == ['10.2.3.4']


def test_preview_waits_for_port_and_returns_pod_address(tmp_path):
    from types import SimpleNamespace
    operation = '00000000-0000-4000-8000-000000000001'
    backend = SimpleNamespace(root=tmp_path, kube=Mock(side_effect=lambda *a, **k: SimpleNamespace(
        returncode=0, stdout=json.dumps({'ready': controller.submit_command.called}).encode())))
    controller = ExecutionPodController(backend, {'preview_port': 8080}, admitted=True)
    controller._get = Mock(return_value={'metadata': {'uid': 'uid'}, 'status': {'phase': 'Running',
                              'podIP': '10.2.3.4'}})
    controller.submit_command = Mock(return_value={'status': 'queued'})
    controller.command_result = Mock(return_value={'status': 'running'})
    controller._read_command = Mock(return_value={'pod_uid': 'uid'})
    request = {'operation_id': operation, 'scratch_space_id': 's', 'run_id': 'r',
               'code': 'serve', 'port': 8080, 'proxy_credential': 'run-token'}
    assert controller.start_preview(request) == {'operation_id': operation, 'address': '10.2.3.4:8080'}
    command = controller.submit_command.call_args.args[0]
    assert command['background'] is True
    assert command['proxy_credential'] == 'run-token'


def test_stop_fences_a_preview_waiting_for_command_admission(tmp_path):
    import time
    from concurrent.futures import ThreadPoolExecutor
    from threading import Event
    from types import SimpleNamespace
    from execution_pod import ExecutionPodError, REFUSAL_RETENTION_SECONDS

    operation = '00000000-0000-4000-8000-000000000001'
    request = {'operation_id': operation, 'scratch_space_id': 's', 'run_id': 'r',
               'code': 'serve', 'port': 8080}
    pod = {'metadata': {'uid': 'uid'}, 'status': {'phase': 'Running', 'podIP': '10.2.3.4'},
           'spec': {'containers': [{'name': 'execution', 'securityContext': {}}]}}
    entered, resume = Event(), Event()

    def wait_for_pod(*_):
        entered.set()
        assert resume.wait(5)
        return pod

    backend = SimpleNamespace(root=tmp_path)
    controller = ExecutionPodController(backend, {'preview_port': 8080}, admitted=True)
    lookups = iter((lambda: pod, wait_for_pod))
    controller._get = lambda *_: next(lookups)()
    controller._port_answers = Mock(return_value=False)
    controller._old_helper_image = Mock(return_value=False)
    controller._admitted_uid = Mock(return_value='uid')
    submit = Mock(side_effect=AssertionError('the stopped preview reached the command queue'))
    controller.queues['s'] = SimpleNamespace(submit=submit)

    after_retention = time.time() + REFUSAL_RETENTION_SECONDS + 60
    with ThreadPoolExecutor(max_workers=1) as executor:
        started = executor.submit(controller.start_preview, request)
        try:
            assert entered.wait(5)
            stopped = controller.stop_preview(operation)
            controller.stop_idle(now=after_retention)
        finally:
            resume.set()
        assert stopped == {'operation_id': operation, 'status': 'cancelled', 'outcome': 'not_started'}
        with pytest.raises(ExecutionPodError) as error:
            started.result(timeout=5)
        assert error.value.code == 'command_refused'
    submit.assert_not_called()

    restarted = ExecutionPodController(backend, {'preview_port': 8080}, admitted=True)
    restarted._get = Mock(return_value=pod)
    restarted._port_answers = Mock(return_value=False)
    with pytest.raises(ExecutionPodError) as error:
        restarted.start_preview(request)
    assert error.value.code == 'command_refused'
    assert restarted.stop_preview(operation) == stopped
    restarted.stop_idle(now=after_retention)
    with pytest.raises(ExecutionPodError) as error:
        restarted.command_result(operation)
    assert error.value.code == 'command_not_found'


def test_mcp_routes_start_call_and_stop_a_run_owned_session(tmp_path):
    from types import SimpleNamespace
    operation = '00000000-0000-4000-8000-000000000001'
    def kube(args, data=None, **kwargs):
        if 'ping' in args:
            return SimpleNamespace(returncode=0, stdout=b'{"ready":true}')
        if 'call' in args:
            message = json.loads(data)
            return SimpleNamespace(returncode=0, stdout=json.dumps({'message': {
                'jsonrpc': '2.0', 'id': message['id'], 'result': 'ok'}}).encode())
        raise AssertionError(args)
    controller = ExecutionPodController(SimpleNamespace(root=tmp_path, kube=kube), {}, admitted=True)
    controller.submit_command = Mock(return_value={'status': 'queued'})
    controller.command_result = Mock(return_value={'status': 'running'})
    controller._get = Mock(return_value={'metadata': {'uid': 'uid'}})
    controller._read_command = Mock(return_value={'pod_uid': 'uid', 'pod': 'pod', 'docker_enabled': False,
                                                   'kind': 'mcp_session', 'background': True, 'status': 'running'})
    request = {'operation_id': operation, 'scratch_space_id': 's', 'run_id': 'r', 'install': '',
               'command': ['example'], 'env': {}, 'plugin_data': '.', 'proxy_credential': 'token'}
    assert controller.start_mcp(request) == {'operation_id': operation}
    result = controller.call_mcp({'operation_id': operation, 'timeout_seconds': 3,
                                  'message': {'jsonrpc': '2.0', 'id': 1, 'method': 'ping'}})
    assert result == {'message': {'jsonrpc': '2.0', 'id': 1, 'result': 'ok'}}
    assert controller.submit_command.call_args.args[0]['proxy_credential'] == 'token'


def test_left_running_record_is_listed_and_its_log_is_readable(tmp_path):
    import base64
    import http.client
    import threading
    from http.server import ThreadingHTTPServer
    from types import SimpleNamespace
    from handler_fixture import Handler
    from sandbox_v2 import operation_output
    operation = '00000000-0000-4000-8000-000000000001.left'
    (tmp_path / (operation + '.stdout')).write_bytes(b'left output')
    def kube(args, **kwargs):
        chunk = operation_output(operation, args[-3], None if args[-2] == 'tail' else int(args[-2]),
                                 int(args[-1]), directory=tmp_path)
        return SimpleNamespace(returncode=0, stdout=json.dumps(chunk).encode())
    controller = ExecutionPodController(SimpleNamespace(root=tmp_path, kube=kube), {}, admitted=True)
    controller._command_path(operation).write_text(json.dumps({'operation_id': operation,
        'scratch_space_id': 's', 'run_id': 'r', 'status': 'running', 'background': True, 'pod': 'pod'}))
    assert controller.background_processes('s')['processes'][0]['operation_id'] == operation
    chunk = controller.background_log({'operation_id': operation, 'stream': 'stdout', 'limit': 6})
    assert base64.b64decode(chunk['data']) == b'output'
    server = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
    server.runner = runner_for_controller(controller)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        connection = http.client.HTTPConnection('127.0.0.1', server.server_port)
        connection.request('POST', task_route('background/log'), json.dumps(task_body({'operation_id': operation,
                           'stream': 'stdout', 'limit': 6})), {'Authorization': 'Bearer ' + 'x' * 32})
        response = connection.getresponse()
        assert response.status == 200
        assert base64.b64decode(json.loads(response.read())['data']) == b'output'
        connection.close()
    finally:
        server.shutdown()
        server.server_close()
        thread.join()


def test_foreground_completion_registers_adopted_process_for_its_run(tmp_path):
    from concurrent.futures import Future
    from types import SimpleNamespace
    operation = '00000000-0000-4000-8000-000000000001'
    controller = ExecutionPodController(SimpleNamespace(root=tmp_path, kube=Mock()), {}, admitted=True)
    record = {'operation_id': operation, 'scratch_space_id': 's', 'run_id': 'r', 'pod': 'pod',
              'pod_uid': 'uid', 'status': 'running', 'background': False, 'docker_enabled': False}
    controller._command_path(operation).write_text(json.dumps(record))
    controller.queues['s'] = SimpleNamespace(submit=Mock(return_value=Future()))
    controller._finish_command(record, {'status': 'completed', 'exit_code': 0,
        'left_running': operation + '.left'}, {'stdout': '', 'stderr': '', 'truncated': False})
    result = controller.command_result(operation)
    assert result['left_running'] == operation + '.left'
    processes = controller.background_processes('s')['processes']
    assert [(item['operation_id'], item['run_id'], item['status']) for item in processes] == [
        (operation + '.left', 'r', 'running')]


def test_docker_adopted_result_authentication_rejects_tampering():
    from sandbox_v2 import sign_result
    from execution_pod import verify_adopted_result
    result = {'operation_id': '00000000-0000-4000-8000-000000000001.left',
              'run_id': 'r', 'status': 'stopped'}
    result['auth'] = sign_result(result, b'secret')
    assert verify_adopted_result(result, b'secret')
    assert not verify_adopted_result(dict(result, status='completed'), b'secret')
    assert not verify_adopted_result(result, b'other')


def test_file_routes_write_search_patch_and_manifest(tmp_path):
    import base64
    import http.client
    import threading
    from http.server import ThreadingHTTPServer
    from types import SimpleNamespace
    from handler_fixture import Handler
    from files_v2 import FileService
    root = tmp_path / 'scratch'
    root.mkdir()
    service = FileService(root, tmp_path / 'state')
    def kube(args, data=None, **kwargs):
        result = getattr(service, args[-2])(json.loads(data))
        return SimpleNamespace(returncode=0, stdout=json.dumps({'result': result}).encode())
    controller = ExecutionPodController(SimpleNamespace(root=tmp_path, kube=kube), {}, admitted=True)
    controller._get = Mock(return_value={'metadata': {'uid': 'uid'}, 'status': {'phase': 'Running'}})
    controller._admitted_uid = Mock(return_value='uid')
    server = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
    server.runner = runner_for_controller(controller)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    def post(path, body):
        connection = http.client.HTTPConnection('127.0.0.1', server.server_port)
        connection.request('POST', task_route('files/' + path), json.dumps(task_body(dict(body, scratch_space_id='s'))),
                           {'Authorization': 'Bearer ' + 'x' * 32})
        response = connection.getresponse()
        result = json.loads(response.read())
        assert response.status == 200, result
        connection.close()
        return result
    try:
        assert post('write', {'run_id': 'r', 'path': 'x', 'offset': 0, 'final': True,
                              'data': base64.b64encode(b'hello\n').decode()}) == {'size': 6}
        assert post('search', {'pattern': 'hello', 'regex': False, 'max_results': 5})['matches'] == [
            {'path': 'x', 'line': 1, 'text': 'hello'}]
        patch = '*** Begin Patch\n*** Update File: x\n@@\n-hello\n+world\n*** End Patch\n'
        request = {'run_id': 'r', 'patch': patch,
                   'claim_id': '00000000-0000-4000-8000-000000000001', 'apply': True}
        assert post('patch', request) == {'changed': ['x']}
        assert post('patch', dict(request, apply=False)) == {'changed': ['x']}
        result = post('manifest', {'root': '.', 'ignore_files': [], 'exclude': [], 'include': [], 'max_files': 5})
        assert [(entry['path'], entry['size']) for entry in result['files']] == [('x', 6)]
        assert (root / 'x').read_bytes() == b'world\n'
    finally:
        server.shutdown()
        server.server_close()
        thread.join()


def test_file_helper_failure_on_a_running_pod_is_not_reported_as_an_unavailable_pod(tmp_path):
    from types import SimpleNamespace
    from execution_pod import ExecutionPodError
    controller = ExecutionPodController(SimpleNamespace(
        root=tmp_path, kube=Mock(return_value=SimpleNamespace(returncode=1, stdout=b''))), {}, admitted=True)
    controller._admitted_uid = Mock(return_value='uid')
    controller._get = Mock(return_value={'metadata': {'uid': 'uid'}, 'status': {'phase': 'Running'}})
    with pytest.raises(ExecutionPodError) as failure:
        controller.file_operation('patch', {'scratch_space_id': 's', 'run_id': 'r', 'patch': 'p'})
    # A dropped exec may follow an applied patch, so the server must not repeat it.
    assert failure.value.code == 'file_helper_failed'
    controller._get = Mock(return_value={'metadata': {'uid': 'uid'}, 'status': {'phase': 'Pending'}})
    with pytest.raises(ExecutionPodError) as failure:
        controller.file_operation('patch', {'scratch_space_id': 's', 'run_id': 'r', 'patch': 'p'})
    assert failure.value.code == 'pod_unavailable'


def test_preview_and_mcp_http_routes(tmp_path):
    import http.client
    import threading
    from http.server import ThreadingHTTPServer
    from types import SimpleNamespace
    from handler_fixture import Handler
    preview = '00000000-0000-4000-8000-000000000001'
    mcp = '00000000-0000-4000-8000-000000000002'
    def kube(args, data=None, **kwargs):
        if 'port-check' in args:
            ready = controller.submit_command.called
            return SimpleNamespace(returncode=0, stdout=json.dumps({'ready': ready}).encode())
        if 'ping' in args:
            return SimpleNamespace(returncode=0, stdout=b'{"ready":true}')
        if 'call' in args:
            return SimpleNamespace(returncode=0, stdout=b'{"message":{"jsonrpc":"2.0","id":1,"result":"ok"}}')
        raise AssertionError(args)
    controller = ExecutionPodController(SimpleNamespace(root=tmp_path, kube=kube), {'preview_port': 1234}, admitted=True)
    controller._get = Mock(return_value={'metadata': {'uid': 'uid'}, 'status': {'phase': 'Running', 'podIP': '10.1.2.3'}})
    controller.submit_command = Mock(return_value={'status': 'queued'})
    controller.command_result = Mock(return_value={'status': 'running'})
    controller._read_command = lambda op: {'operation_id': op, 'pod': 'pod', 'pod_uid': 'uid',
        'status': 'running', 'background': True, 'docker_enabled': False,
        'kind': 'mcp_session' if op == mcp else 'preview'}
    controller._stop_command = lambda op, *, reason: {'operation_id': op, 'status': 'stopping'}
    server = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
    server.runner = runner_for_controller(controller)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    def post(path, body):
        connection = http.client.HTTPConnection('127.0.0.1', server.server_port)
        connection.request('POST', task_route('' + path), json.dumps(task_body(body)), {'Authorization': 'Bearer ' + 'x' * 32})
        response = connection.getresponse()
        result = json.loads(response.read())
        assert response.status == 200, result
        connection.close()
        return result
    try:
        result = post('previews/start', {'operation_id': preview, 'scratch_space_id': 's',
                                        'run_id': 'r', 'code': 'serve', 'port': 1234})
        assert result == {'operation_id': preview, 'address': '10.1.2.3:1234'}
        assert post('previews/stop', {'operation_id': preview})['status'] == 'stopping'
        result = post('mcp/start', {'operation_id': mcp, 'scratch_space_id': 's', 'run_id': 'r',
                                    'install': '', 'command': ['server'], 'env': {}, 'plugin_data': '.'})
        assert result == {'operation_id': mcp}
        result = post('mcp/call', {'operation_id': mcp, 'timeout_seconds': 5,
                                   'message': {'jsonrpc': '2.0', 'id': 1, 'method': 'ping'}})
        assert result['message']['result'] == 'ok'
        assert post('mcp/stop', {'operation_id': mcp})['status'] == 'stopping'
    finally:
        server.shutdown()
        server.server_close()
        thread.join()


def test_run_stop_route_is_scoped_and_idempotent(tmp_path):
    import http.client
    import threading
    from http.server import ThreadingHTTPServer
    from types import SimpleNamespace
    from handler_fixture import Handler
    operation = '00000000-0000-4000-8000-000000000001'
    controller = ExecutionPodController(SimpleNamespace(root=tmp_path), {}, admitted=True)
    controller._command_path(operation).write_text(json.dumps({'operation_id': operation, 'scratch_space_id': 's',
        'run_id': 'r', 'status': 'running', 'background': True}))
    controller._stop_command = lambda op, *, reason: controller._update_command(op, status='stopped', stop_reason=reason)
    server = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
    server.runner = runner_for_controller(controller)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    def stop(run):
        connection = http.client.HTTPConnection('127.0.0.1', server.server_port)
        connection.request('POST', task_route('runs/stop'), json.dumps(task_body({'scratch_space_id': 's', 'run_id': run, 'reason': 'run_cancelled'})),
                           {'Authorization': 'Bearer ' + 'x' * 32})
        response = connection.getresponse()
        result = json.loads(response.read())
        assert response.status == 200
        connection.close()
        return result
    try:
        assert stop('other') == {'stopped': []}
        assert stop('r') == {'stopped': [operation]}
        assert stop('r') == {'stopped': []}
        assert controller.background_processes('s')['processes'][0]['stop_reason'] == 'run_cancelled'
    finally:
        server.shutdown()
        server.server_close()
        thread.join()


def test_mcp_run_stop_route_stops_only_the_runs_stdio_sessions(tmp_path):
    import http.client
    import threading
    from http.server import ThreadingHTTPServer
    from types import SimpleNamespace
    from handler_fixture import Handler
    session, other_run, left, ended = (f'00000000-0000-4000-8000-00000000000{n}' for n in range(1, 5))
    controller = ExecutionPodController(SimpleNamespace(root=tmp_path), {}, admitted=True)
    for operation, run, kind, status in ((session, 'r', 'mcp_session', 'running'),
                                         (other_run, 'other', 'mcp_session', 'running'),
                                         (left, 'r', 'left', 'running'),
                                         (ended, 'r', 'mcp_session', 'stopped')):
        controller._command_path(operation).write_text(json.dumps({
            'operation_id': operation, 'scratch_space_id': 's', 'run_id': run, 'kind': kind,
            'status': status, 'background': True}))
    stopped = []
    def stop_command(op, *, reason):
        stopped.append(op)
        # The watcher records the end a moment after the stop request.
        threading.Timer(.2, lambda: controller._update_command(op, status='stopped', stop_reason=reason)).start()
        return {'operation_id': op, 'status': 'stopping'}
    controller._stop_command = stop_command
    server = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
    server.runner = runner_for_controller(controller)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    def stop(run):
        connection = http.client.HTTPConnection('127.0.0.1', server.server_port)
        connection.request('POST', task_route('mcp/stop_run'), json.dumps(task_body({'scratch_space_id': 's', 'run_id': run})),
                           {'Authorization': 'Bearer ' + 'x' * 32})
        response = connection.getresponse()
        result = json.loads(response.read())
        assert response.status == 200, result
        connection.close()
        return result
    try:
        assert stop('r') == {'stopped': [session]}
        assert stopped == [session]
        assert controller._read_command(session)['status'] == 'stopped'
        # A Background process the Run left and another Run's session keep running.
        assert controller._read_command(left)['status'] == 'running'
        assert controller._read_command(other_run)['status'] == 'running'
        assert stop('r') == {'stopped': []}
    finally:
        server.shutdown()
        server.server_close()
        thread.join()


def test_python_start_http_route_passes_credential_without_persisting_it(tmp_path):
    import http.client
    import threading
    from http.server import ThreadingHTTPServer
    from types import SimpleNamespace
    from handler_fixture import Handler
    backend = SimpleNamespace(root=tmp_path, kube=Mock(return_value=SimpleNamespace(returncode=0,
                              stdout=b'{"available":true}')))
    controller = ExecutionPodController(backend, {}, admitted=True)
    controller._get = Mock(return_value={'metadata': {'uid': 'uid'}, 'status': {'phase': 'Running'},
        'spec': {'containers': [{'name': 'execution', 'securityContext': {}}]}})
    controller.submit_command = Mock(return_value={'status': 'queued'})
    server = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
    server.runner = runner_for_controller(controller)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        connection = http.client.HTTPConnection('127.0.0.1', server.server_port)
        connection.request('POST', task_route('python/start'), json.dumps(task_body({'scratch_space_id': 's', 'run_id': 'r',
                           'proxy_credential': 'canary-token'})), {'Authorization': 'Bearer ' + 'x' * 32})
        response = connection.getresponse()
        result = json.loads(response.read())
        assert response.status == 200
        assert result['run_id'] == 'r'
        assert controller.submit_command.call_args.args[0]['proxy_credential'] == 'canary-token'
        assert 'canary-token' not in controller._python_session_path('s', 'r').read_text()
        connection.close()
    finally:
        server.shutdown()
        server.server_close()
        thread.join()


def test_command_submit_http_keeps_proxy_credential_out_of_journal(tmp_path):
    import http.client
    import threading
    from concurrent.futures import Future
    from http.server import ThreadingHTTPServer
    from types import SimpleNamespace
    from handler_fixture import Handler
    operation = '00000000-0000-4000-8000-000000000001'
    controller = ExecutionPodController(SimpleNamespace(root=tmp_path),
                                        {'proxy_endpoint': 'http://proxy:8080'}, admitted=True)
    controller._get = Mock(return_value={'metadata': {'uid': 'uid'}, 'status': {'phase': 'Running'},
        'spec': {'containers': [{'name': 'execution', 'securityContext': {}}]}})
    controller._old_helper_image = Mock(return_value=False)
    controller._admitted_uid = Mock(return_value='uid')
    controller.queues['s'] = SimpleNamespace(submit=Mock(return_value=Future()))
    server = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
    server.runner = runner_for_controller(controller)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        connection = http.client.HTTPConnection('127.0.0.1', server.server_port)
        request = {'operation_id': operation, 'scratch_space_id': 's', 'run_id': 'r', 'code': 'true',
                   'proxy_credential': 'canary-token'}
        connection.request('POST', task_route('commands/submit'), json.dumps(task_body(request)),
                           {'Authorization': 'Bearer ' + 'x' * 32})
        response = connection.getresponse()
        assert response.status == 200
        assert json.loads(response.read())['status'] == 'queued'
        journal = json.loads(controller._command_path(operation).read_text())
        assert journal['proxy_credential_given'] is True
        assert 'canary-token' not in json.dumps(journal)
        assert controller.process_proxies[operation] == 'http://aidash:canary-token@proxy:8080'
        connection.close()
    finally:
        server.shutdown()
        server.server_close()
        thread.join()


def test_command_resend_with_a_new_credential_is_the_same_command(tmp_path):
    """#1822: a resend that only carries a new Run Credential is the same command; a conflict names fields, never values."""
    import http.client
    import threading
    from concurrent.futures import Future
    from http.server import ThreadingHTTPServer
    from types import SimpleNamespace
    from handler_fixture import Handler
    operation = '00000000-0000-4000-8000-000000000001'
    controller = ExecutionPodController(SimpleNamespace(root=tmp_path),
                                        {'proxy_endpoint': 'http://proxy:8080'}, admitted=True)
    controller._get = Mock(return_value={'metadata': {'uid': 'uid'}, 'status': {'phase': 'Running'},
        'spec': {'containers': [{'name': 'execution', 'securityContext': {}}]}})
    controller._old_helper_image = Mock(return_value=False)
    controller._admitted_uid = Mock(return_value='uid')
    queue = SimpleNamespace(submit=Mock(return_value=Future()))
    controller.queues['s'] = queue
    server = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
    server.runner = runner_for_controller(controller)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()

    def submit(credential, code='true'):
        connection = http.client.HTTPConnection('127.0.0.1', server.server_port)
        request = {'operation_id': operation, 'scratch_space_id': 's', 'run_id': 'r', 'code': code,
                   'proxy_credential': credential}
        connection.request('POST', task_route('commands/submit'), json.dumps(task_body(request)),
                           {'Authorization': 'Bearer ' + 'x' * 32})
        response = connection.getresponse()
        status, body = response.status, json.loads(response.read())
        connection.close()
        return status, body

    try:
        with patch('execution_pod.log') as log:
            first = submit('first-token')
            assert first[0] == 200
            # The reply to the first send was lost; the server resends with the
            # credential it issued for the resend.
            assert submit('second-token') == first
            log.warning.assert_not_called()
            assert queue.submit.call_count == 1
            # The process keeps the credential it started with.
            assert 'first-token' in controller.process_proxies[operation]
            status, body = submit('second-token', code='false')
        assert (status, body['code']) == (409, 'command_conflict')
        (template, fields), _ = log.warning.call_args
        assert template == 'command_conflict %s'
        assert 'changed=code ' in fields and 'added=- removed=-' in fields
        journal = json.loads(controller._command_path(operation).read_text())
        assert 'first-token' not in json.dumps(journal) + fields
        assert 'second-token' not in fields
    finally:
        server.shutdown()
        server.server_close()
        thread.join()


def test_stopping_one_command_leaves_the_runs_other_commands(tmp_path):
    from types import SimpleNamespace
    from execution_pod import ExecutionPodError
    controller = ExecutionPodController(SimpleNamespace(root=tmp_path), {}, admitted=True)
    records = {'a': {'operation_id': 'a', 'scratch_space_id': 's', 'run_id': 'r', 'status': 'running'},
               'b': {'operation_id': 'b', 'scratch_space_id': 's', 'run_id': 'r', 'status': 'running'},
               'bg': {'operation_id': 'bg', 'scratch_space_id': 's', 'run_id': 'r', 'status': 'running',
                      'background': True}}
    controller._read_command = lambda operation: records[operation]
    controller._stop_command = Mock(return_value={'operation_id': 'a', 'status': 'stopped'})
    assert controller.stop_command('a') == {'operation_id': 'a', 'status': 'stopped'}
    controller._stop_command.assert_called_once_with('a')
    with pytest.raises(ExecutionPodError):
        controller.stop_command('bg')


def test_the_preview_stop_route_stops_only_live_previews(tmp_path):
    from types import SimpleNamespace
    from execution_pod import ExecutionPodError
    controller = ExecutionPodController(SimpleNamespace(root=tmp_path), {}, admitted=True)
    preview = '00000000-0000-4000-8000-000000000001'
    shell = '00000000-0000-4000-8000-000000000002'
    kinds = {preview: 'preview', shell: 'shell'}
    controller._read_command = lambda operation: {'operation_id': operation, 'kind': kinds[operation],
                                                  'background': True, 'status': 'running'}
    controller.stop_background = Mock(return_value={'operation_id': preview, 'status': 'stopping'})
    assert controller.stop_preview(preview)['status'] == 'stopping'
    with pytest.raises(ExecutionPodError) as error:
        controller.stop_preview(shell)
    assert error.value.code == 'command_conflict'
    controller.stop_background.assert_called_once_with(preview)


@pytest.mark.parametrize(('record_uid', 'current_uid', 'terminated_uid', 'ended'), [
    ('original', 'replacement', None, True),
    ('original', 'original', None, False),
    ('original', None, None, False),
    ('original', None, 'other', False),
    ('original', None, 'original', True),
    (None, 'replacement', None, False),
])
def test_background_end_requires_pod_identity_evidence(tmp_path, record_uid, current_uid, terminated_uid, ended):
    from types import SimpleNamespace
    from control import scratch_resource_name

    operation = '00000000-0000-4000-8000-000000000001'
    controller = ExecutionPodController(SimpleNamespace(root=tmp_path), {}, admitted=True)
    name = scratch_resource_name('s')
    if terminated_uid:
        directory = tmp_path / 'execution-v2-spaces'
        directory.mkdir()
        (directory / (name + '.json')).write_text(json.dumps({'terminated_pods': [terminated_uid]}))
    if record_uid:
        controller._command_path(operation).write_text(json.dumps({
            'operation_id': operation, 'run_id': 'r', 'scratch_space_id': 's',
            'pod_uid': record_uid, 'status': 'completed', 'left_running': operation + '.left',
        }))
    controller._get = Mock(return_value={'metadata': {'uid': current_uid}} if current_uid else None)
    assert controller.background_ended('s', 'r', operation) == {'ended': ended}


def test_python_stop_waits_for_run_session_termination(tmp_path):
    from types import SimpleNamespace

    controller = ExecutionPodController(SimpleNamespace(root=tmp_path), {}, admitted=True)
    operation = '00000000-0000-4000-8000-000000000001'
    controller._command_path(operation).write_text(json.dumps({
        'operation_id': operation, 'scratch_space_id': 's', 'run_id': 'r', 'kind': 'python_session',
        'status': 'running', 'background': True,
    }))
    controller._stop_command = Mock(side_effect=lambda op, *, reason: controller._update_command(op, status='stopped', stop_reason=reason))
    assert controller.stop_python('s', 'r') == {'stopped': [operation]}
    assert controller._read_command(operation)['status'] == 'stopped'


def test_terminal_session_stop_fences_late_starts_and_retries_failed_stops(tmp_path):
    from types import SimpleNamespace
    from execution_pod import ExecutionPodError

    controller = ExecutionPodController(SimpleNamespace(root=tmp_path), {}, admitted=True)
    session, background = (f'00000000-0000-4000-8000-00000000000{n}' for n in range(1, 3))
    for operation, kind in ((session, 'mcp_session'), (background, 'left')):
        controller._command_path(operation).write_text(json.dumps({
            'operation_id': operation, 'scratch_space_id': 's', 'run_id': 'r',
            'kind': kind, 'status': 'running', 'background': True,
        }))
    controller._stop_command = Mock(side_effect=RuntimeError('unavailable'))
    with pytest.raises(ExecutionPodError, match='unavailable'):
        controller.stop_sessions('s', 'r')

    # A delayed start cannot reopen a session after the fence is written,
    # including when the retry goes to a restarted controller.
    controller = ExecutionPodController(SimpleNamespace(root=tmp_path), {}, admitted=True)
    with pytest.raises(ExecutionPodError, match='sessions have ended'):
        controller.start_python('s', 'r')
    with pytest.raises(ExecutionPodError, match='sessions have ended'):
        controller.submit_command({'operation_id': session, 'scratch_space_id': 's',
                                   'run_id': 'r', 'code': 'server'}, kind='mcp_session')
    controller._stop_command = Mock(side_effect=lambda op, *, reason: controller._update_command(op, status='stopped', stop_reason=reason))
    assert controller.stop_sessions('s', 'r') == {'stopped': [session]}
    assert controller.stop_sessions('s', 'r') == {'stopped': []}
    assert controller._read_command(background)['status'] == 'running'


def test_space_purge_removes_its_session_fences_after_restart(tmp_path):
    from types import SimpleNamespace

    backend = SimpleNamespace(root=tmp_path)
    controller = ExecutionPodController(backend, {}, admitted=True)
    controller.stop_sessions('s', 'r')
    controller.stop_sessions('other', 'r')

    restarted = ExecutionPodController(backend, {}, admitted=True)
    restarted._get = Mock(return_value=None)
    restarted._stop = Mock()
    restarted._delete = Mock()
    restarted.delete('s')
    assert not restarted._session_stop_path('s', 'r').exists()
    assert restarted._session_stop_path('other', 'r').exists()


def test_idle_maintenance_expires_only_old_session_fences(tmp_path):
    import os
    import time
    from types import SimpleNamespace
    from execution_pod import ExecutionPodError

    backend = SimpleNamespace(root=tmp_path)
    controller = ExecutionPodController(backend, {}, admitted=True)
    controller.stop_sessions('s', 'old')
    controller.stop_sessions('s', 'recent')
    now = time.time()
    old = now - 2 * 86400
    expired = controller._session_stop_path('s', 'old')
    os.utime(expired, (old, old))

    restarted = ExecutionPodController(backend, {}, admitted=True)
    restarted.stop_idle(now=now + 15 * 60)
    assert not expired.exists()
    with pytest.raises(ExecutionPodError, match='sessions have ended'):
        restarted.start_python('s', 'recent')


def test_background_end_on_same_pod_requires_authenticated_supervisor_evidence(tmp_path):
    from types import SimpleNamespace
    from sandbox_v2 import sign_result

    operation = '00000000-0000-4000-8000-000000000001'
    token = '1' * 64
    outcome = {'operation_id': operation + '.left', 'run_id': 'r', 'status': 'completed'}
    observed = SimpleNamespace(returncode=0, stdout=json.dumps(outcome).encode())
    backend = SimpleNamespace(root=tmp_path, kube=Mock(return_value=observed))
    controller = ExecutionPodController(backend, {}, admitted=True)
    controller._command_path(operation).write_text(json.dumps({
        'operation_id': operation, 'run_id': 'r', 'scratch_space_id': 's',
        'pod_uid': 'same', 'status': 'completed', 'result_proof_key': token,
    }))
    controller._get = Mock(return_value={'metadata': {'uid': 'same'}})
    assert controller.background_ended('s', 'r', operation, 'same') == {'ended': False}

    outcome['auth'] = sign_result(outcome, token.encode('ascii'))
    observed.stdout = json.dumps(outcome).encode()
    assert controller.background_ended('s', 'r', operation, 'same') == {'ended': True}


def test_background_retirement_survives_parent_journal_expiry(tmp_path, monkeypatch):
    from concurrent.futures import Future
    from types import SimpleNamespace
    from execution_pod import JOURNAL_RETENTION_SECONDS
    from sandbox_v2 import sign_result

    operation = '00000000-0000-4000-8000-000000000001'
    left = operation + '.left'
    token = '1' * 64
    backend = SimpleNamespace(root=tmp_path, kube=Mock())
    controller = ExecutionPodController(backend, {}, admitted=True)
    record = {'operation_id': operation, 'scratch_space_id': 's', 'run_id': 'r',
              'pod': 'pod', 'pod_uid': 'same', 'status': 'running', 'background': False,
              'result_proof_key': token}
    controller._command_path(operation).write_text(json.dumps(record))
    controller.queues['s'] = SimpleNamespace(submit=Mock(return_value=Future()))
    with monkeypatch.context() as clock:
        clock.setattr('time.time', lambda: 1)
        controller._finish_command(record, {'status': 'completed', 'left_running': left},
                                   {'stdout': '', 'stderr': '', 'truncated': False})

    restarted = ExecutionPodController(backend, {}, admitted=True)
    restarted._get = Mock(return_value={'metadata': {'uid': 'same'}})
    restarted.prune_space('s', now=JOURNAL_RETENTION_SECONDS + 2)
    assert not restarted._command_path(operation).exists()

    result = {'operation_id': left, 'run_id': 'r', 'status': 'completed'}
    reply = SimpleNamespace(returncode=0, stdout=json.dumps(result).encode())
    backend.kube.return_value = reply
    assert restarted.background_ended('s', 'r', operation, 'same') == {'ended': False}
    result['auth'] = sign_result(result, token.encode('ascii'))
    reply.stdout = json.dumps(result).encode()
    assert restarted.background_ended('s', 'r', operation, 'same') == {'ended': True}


@pytest.mark.parametrize('status', ['running', 'interrupted'])
def test_recovered_signed_session_result_survives_missing_output(tmp_path, monkeypatch, status):
    import time
    from types import SimpleNamespace
    from sandbox_v2 import sign_result

    operation = '00000000-0000-4000-8000-000000000001'
    token = '1' * 64
    outcome = {'operation_id': operation, 'run_id': 'r', 'status': 'stopped', 'output_incomplete': False}
    outcome['auth'] = sign_result(outcome, token.encode('ascii'))

    def kube(args, **kwargs):
        helper = args[args.index('/.aidash-helpers/sandbox_v2.py') + 1]
        if helper == 'claim':
            return SimpleNamespace(returncode=0, stdout=b'{"created":false}')
        if helper == 'result':
            return SimpleNamespace(returncode=0, stdout=json.dumps(outcome).encode())
        raise FileNotFoundError('saved output missing')

    controller = ExecutionPodController(SimpleNamespace(root=tmp_path, kube=kube), {}, admitted=True)
    controller._get = Mock(return_value={'metadata': {'uid': 'same'}})
    controller._command_path(operation).write_text(json.dumps({
        'operation_id': operation, 'scratch_space_id': 's', 'run_id': 'r', 'pod': 'pod',
        'pod_uid': 'same', 'kind': 'python_session', 'status': status, 'background': True,
        'terminal_at': time.time(), 'result_proof_key': token, 'stdout': 'cGFydA==',
    }))
    monkeypatch.setattr('execution_pod.OUTPUT_RETRY_SECONDS', 0)
    if status == 'running':
        controller._resume_command(operation)
    result = controller.command_result(operation)
    assert result['status'] == 'stopped'
    assert result['stdout'] == 'cGFydA=='
    assert result['truncated'] is True
    assert 'output was lost' in result['message'].lower()
