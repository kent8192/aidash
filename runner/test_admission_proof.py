"""Exercise Runner startup with Kubernetes and the node adapter replaced."""
import json
import resource
import sys
from types import SimpleNamespace
from unittest.mock import Mock, patch
import uuid

import pytest

from control import PROBE_BOOTSTRAP, Rejected, Runner
from execution_pod import ExecutionPodController, verify_user_probe
from handler_fixture import Handler
from task_pods import allocation_key


@pytest.fixture
def cluster(tmp_path, monkeypatch):
    monkeypatch.delenv('AIDASH_EXECUTION_POD_CONFIG', raising=False)
    config = dict(journal=str(tmp_path), namespace='runner', image='sandbox@sha256:' + 'a' * 64,
                  runtime_class='runsc', kubectl='kubectl', node_guard=['guard'], maximum_seconds=600,
                  cpu=2, processes=128, memory_bytes=2 << 30, working_bytes=8191, temporary_bytes=4096)
    report = dict(protocol='aidash-admission-probe/2', kernel='4.19-gvisor', uid=10000, process_limit=128,
                  guest_capacity_verified=112, fork_denied=True, root_read_only=True,
                  service_account_absent=True, host_sockets_absent=True, physical_page_size=4096,
                  disk_enforced={'/work': True, '/tmp': True},
                  egress_denied={'169.254.169.254': True, '1.1.1.1': True})
    state = SimpleNamespace(report=report, limits={}, pods=[], events=[], runtime='runsc',
                            frozen=True, stopped=True, reads=['MQ==', 'MQ=='])

    def kube(self, args, data=None, **kwargs):
        result = {}
        if args[:2] == ['get', 'runtimeclass']:
            result = {'handler': state.runtime}
        elif args[:2] == ['get', 'networkpolicies']:
            result = {'items': []}
        elif args[0] == 'create':
            pod = json.loads(data)
            state.pods.append(pod)
            pod['metadata']['uid'] = str(uuid.uuid4())
            pod['spec']['nodeName'] = 'node'
            pod['status'] = {'containerStatuses': [{'name': 'execution', 'containerID': 'containerd://abc'}]}
            result = pod
        elif args[:2] == ['get', 'pod']:
            result = state.pods[-1]
        elif args[0] == 'exec':
            state.events.append('exec')
            result = state.report
        elif args[0] == 'delete':
            state.events.append('delete')
        elif args[0] not in ('apply', 'wait'):
            raise AssertionError(args)
        return SimpleNamespace(stdout=json.dumps(result).encode(), returncode=0)

    def guard(self, binding, action, **fields):
        state.events.append(action)
        assert binding['pod_uid'] == state.pods[-1]['metadata']['uid']
        assert binding['container_id'] == 'abc'
        if action == 'limits':
            return dict(fields, working_bytes=8192, swap_bytes=0) | state.limits
        if action == 'freeze':
            return {'writer_frozen': state.frozen}
        if action == 'read':
            return {'data': state.reads.pop(0)}
        assert action == 'terminate'
        return {'termination_confirmed': state.stopped}

    monkeypatch.setattr(Runner, 'kube', kube)
    monkeypatch.setattr(Runner, 'guard', guard)
    monkeypatch.setattr(Runner, 'manifest', Mock(side_effect=AssertionError('legacy manifest')))
    monkeypatch.setattr(Runner, 'exec_collector', Mock(side_effect=AssertionError('legacy collector')))
    monkeypatch.setattr('threading.Thread.start', Mock())
    monkeypatch.setattr('control.time.sleep', Mock())
    state.start = lambda: Runner(config)
    return state


def health(runner):
    handler = object.__new__(Handler)
    runner.token = 'fixture'
    handler.server, handler.command, handler.path = Mock(runner=runner), 'GET', '/v1/health'
    handler.headers = {'Authorization': 'Bearer fixture'}
    return handler.handle_request()


def test_disposable_proof_to_health_without_operations(cluster):
    with patch.object(Runner, 'accept', side_effect=AssertionError('legacy dispatch')):
        runner = cluster.start()
    result = health(runner)
    assert result['verified'] and result['python_verified'] and runner.proven
    assert result['probe']['resources']['host_tasks'] == 512
    assert not list(runner.operation_files())
    assert not runner.execution_pods.admitted
    with pytest.raises(ValueError, match='root user'):
        verify_user_probe(result['probe'], docker=False, processes=128)
    assert cluster.events == ['limits', 'exec', 'terminate', 'delete',
                              'freeze', 'read', 'read', 'terminate', 'delete']
    for pod in cluster.pods:
        assert pod['metadata']['labels']['aidash-sandbox'] == 'true'
        assert not pod['spec']['automountServiceAccountToken']
        worker, = pod['spec']['containers']
        assert worker['securityContext']['runAsUser'] == 10000
        assert worker['securityContext']['runAsNonRoot']
        assert worker['securityContext']['readOnlyRootFilesystem']
        assert 'isolated_worker.py' not in str(worker) and 'profile_io.py' not in str(worker)


@pytest.mark.parametrize('change', [
    {'report': {'uid': 0}}, {'report': {'uid': 10001}}, {'report': {'kernel': 'linux'}},
    {'report': {'guest_capacity_verified': 40}}, {'report': {'process_limit': 64}},
    {'report': {'physical_page_size': 0}}, {'report': {'fork_denied': False}},
    {'report': {'protocol': None}}, {'report': {'protocol': 'aidash-admission-probe/1'}},
    {'report': {'egress_denied': {}}}, {'report': {'egress_denied': {'1.1.1.1': True, '169.254.169.254': False}}},
    {'limits': {'host_tasks': 128}}, {'limits': {'memory_bytes': 1}}, {'limits': {'swap_bytes': 1}},
    {'limits': {'processes': 64}}, {'limits': {'working_bytes': 8191}},
    {'reads': ['MQ==', 'Mg==']}, {'reads': ['', '']}, {'frozen': False}, {'stopped': False},
    {'runtime': 'runc'},
])
def test_failed_recheck_revokes_both_profiles(cluster, change):
    runner = cluster.start()
    assert runner.proven
    runner.execution_pods.admitted = True
    runner.execution_pods.config['enabled'] = True
    cluster.reads = ['MQ==', 'MQ==']
    for key, value in change.items():
        if isinstance(value, dict):
            getattr(cluster, key).update(value)
        else:
            setattr(cluster, key, value)
    runner.verify_admission()
    result = health(runner)
    assert not runner.proven and not result['verified'] and not result['python_verified']
    assert result['probe'] is None
    assert not runner.execution_pods.admitted
    assert cluster.events.count('delete') == len(cluster.pods)
    with pytest.raises(Rejected) as refusal:
        runner.accept({})
    assert refusal.value.args[0] == 503


@pytest.mark.parametrize('failure', ['runtime', 'network', 'freeze'])
def test_failed_startup_recovers_background_watch_and_delivers_stop(cluster, tmp_path, failure):
    if failure == 'runtime':
        cluster.runtime = 'runc'
    elif failure == 'network':
        cluster.report['egress_denied']['1.1.1.1'] = False
    else:
        cluster.frozen = False
    binding = dict(pod_id='task', pod_generation=1, layer_id='layer')
    root = tmp_path / 'task-pods' / 'task'
    directory = root / allocation_key(binding) / 'execution-v2'
    directory.mkdir(parents=True)
    (root / 'placement.json').write_text(json.dumps(binding))
    operation = str(uuid.uuid4())
    record = dict(operation_id=operation, background=True, status='running', pod='pod', pod_uid='uid')
    (directory / (operation + '.json')).write_text(json.dumps(record))
    with patch.object(ExecutionPodController, '_watch_background') as watch:
        runner = cluster.start()
        watch.assert_called_once_with(record, claim=True)
    controller = runner.task_pods.controller(binding)
    assert not controller.admitted and not runner.proven
    with patch.object(controller.backend, 'kube', return_value=SimpleNamespace(stdout=b'{"metadata":{"uid":"uid"}}')) as kube:
        assert controller.stop_background(operation)['status'] == 'stopping'
        assert any(call.args[0][0] == 'exec' and operation in call.args[0] for call in kube.call_args_list)


@pytest.mark.parametrize('standalone', [True, False])
def test_bootstrap_uses_loopback_and_sets_both_guest_limits_before_probe(standalone):
    with (patch.object(sys, 'argv', ['-c', '8191', '4096', '128']),
          patch('pathlib.Path.exists', return_value=standalone),
          patch('resource.setrlimit') as set_limit,
          patch('runpy.run_path') as run):
        exec(PROBE_BOOTSTRAP, {})
        set_limit.assert_called_once_with(resource.RLIMIT_NPROC, (128, 128))
        assert sys.argv[1:] == ['8191', '4096']
        filename = 'admission_probe.py' if standalone else 'probe.py'
        run.assert_called_once_with('/opt/aidash/' + filename, run_name='__main__')


def test_broken_positive_control_prevents_negative_probe():
    with (patch.object(sys, 'argv', ['-c', '8191', '4096', '128']),
          patch('resource.setrlimit'), patch('runpy.run_path') as run,
          patch('socket.create_connection', side_effect=OSError('loopback unavailable'))):
        with pytest.raises(OSError, match='loopback unavailable'):
            exec(PROBE_BOOTSTRAP, {})
        run.assert_not_called()


def test_only_dispatched_operations_are_watched_after_failed_proof(cluster, tmp_path):
    cluster.runtime = 'runc'
    for status, executed in [('accepted', False), ('running', True)]:
        (tmp_path / (status + '.json')).write_text(json.dumps(
            dict(operation_id=status, status=status, executed=executed)))
    with patch.object(Runner, 'start') as start:
        runner = cluster.start()
        start.assert_called_once_with('running')
    assert runner.activity()['busy']
