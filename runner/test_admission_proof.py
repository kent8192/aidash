"""Exercise Runner startup with Kubernetes and the node adapter replaced."""
import json
import resource
import sys
from types import SimpleNamespace
from unittest.mock import Mock, patch
import uuid

import pytest

from control import PROBE_BOOTSTRAP, SIDECAR, Rejected, Runner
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
                            frozen=True, stopped=True, reads=['MQ==', 'MQ=='], objects={}, deleted=set(),
                            preconditions=[])

    def kube(self, args, data=None, **kwargs):
        result = {}
        if args[:2] == ['delete', '--raw']:
            # Kubernetes checks the UID precondition atomically.
            assert args[2].startswith('/api/v1/namespaces/runner/pods/') and args[3:] == ['-f', '-']
            name, uid = args[2].rsplit('/', 1)[1], json.loads(data)['preconditions']['uid']
            state.preconditions.append((name, uid))
            live = state.objects.get(name) or next((pod for pod in state.pods if pod['metadata']['name'] == name
                                                    and name not in state.deleted), None)
            if live is None:
                raise RuntimeError('NotFound')
            if live['metadata']['uid'] != uid:
                raise RuntimeError('Conflict: Precondition failed: UID in precondition')
            if name in state.objects:
                # Pods that existed before this Runner started.
                state.events.append(('retire', name))
                del state.objects[name]
            else:
                state.events.append('delete')
                state.deleted.add(name)
            return SimpleNamespace(stdout=b'', returncode=0)
        if args[:2] == ['get', 'pod'] and args[2] in state.objects:
            return SimpleNamespace(stdout=json.dumps(state.objects[args[2]]).encode(), returncode=0)
        if args[:2] == ['get', 'pod'] and args[2].startswith('operation-') and (args[2] in state.deleted or args[2] not in {
                pod['metadata']['name'] for pod in state.pods}):
            return SimpleNamespace(stdout=b'', returncode=0)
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
    state.path = tmp_path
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
    assert not list(cluster.path.glob('*.admission'))
    for pod in cluster.pods:
        assert pod['metadata']['labels']['aidash-sandbox'] == 'true'
        assert pod['metadata']['labels']['aidash-admission-probe'] == runner.instance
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
        # Command recovery runs from the Pod watch whatever the proof says; a
        # failed proof must not keep it from reattaching the background watch.
        runner.task_pods.controller(binding).recover_commands()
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
            dict(operation_id=status, status=status, executed=executed, sidecar=SIDECAR)))
    with patch.object(Runner, 'start') as start:
        runner = cluster.start()
        start.assert_called_once_with('running')
    assert runner.activity()['busy']


def abandoned(cluster, instance, *, uid='abandoned-uid', labels=None, recorded_uid='abandoned-uid'):
    name = 'operation-' + str(uuid.uuid4())
    area = str(uuid.uuid4())
    pod = dict(metadata=dict(name=name, uid=uid, labels=labels if labels is not None else {
        'aidash-sandbox': 'true', 'aidash-area': area, 'aidash-admission-probe': instance}))
    cluster.objects[name] = pod
    (cluster.path / (name + '.admission')).write_text(json.dumps(
        dict(name=name, area_id=area, instance=instance, pod_uid=recorded_uid)))
    return name


def restarted(cluster):
    """The previous process exited, releasing the journal owner lock."""
    previous = cluster.start()
    previous.owner.close()
    cluster.reads = ['MQ==', 'MQ==']
    return previous.instance


def test_restart_retires_only_the_abandoned_admission_pod(cluster):
    instance = restarted(cluster)
    cluster.events.clear()
    # An ordinary operation Pod with its journal record must survive.
    operation = str(uuid.uuid4())
    ordinary = 'operation-' + operation
    cluster.objects[ordinary] = dict(metadata=dict(name=ordinary, uid='ordinary-uid', labels={
        'aidash-sandbox': 'true', 'aidash-area': str(uuid.uuid4())}))
    (cluster.path / (operation + '.json')).write_text(json.dumps(
        dict(operation_id=operation, status='completed', executed=True, termination_confirmed=True,
             sidecar=SIDECAR)))
    probe = abandoned(cluster, instance)
    # Created before its UID was recorded: label and area still identify it.
    unrecorded = abandoned(cluster, instance, recorded_uid=None)
    # The recorded Pod is gone and another object took the name: never delete it.
    replaced = abandoned(cluster, instance, uid='other-uid')
    with patch.object(Runner, 'start'):
        runner = cluster.start()
    assert runner.proven
    retired = [event for event in cluster.events if isinstance(event, tuple)]
    assert sorted(retired) == sorted([('retire', probe), ('retire', unrecorded)])
    # Each deletion is bound to the verified UID, the live one when none was recorded.
    assert {(probe, 'abandoned-uid'), (unrecorded, 'abandoned-uid')} <= set(cluster.preconditions)
    assert replaced not in {name for name, _ in cluster.preconditions}
    assert set(cluster.objects) == {ordinary, replaced}
    assert not list(cluster.path.glob('*.admission'))
    assert (cluster.path / (operation + '.json')).exists()


def test_unconfirmed_admission_pod_deletion_is_retried_at_next_startup(cluster):
    instance = restarted(cluster)
    probe = abandoned(cluster, instance)
    original = Runner.kube

    def failing(self, args, data=None, **kwargs):
        if args[:2] == ['delete', '--raw'] and args[2].endswith('/' + probe):
            raise RuntimeError('etcdserver: request timed out')
        return original(self, args, data, **kwargs)

    with patch.object(Runner, 'kube', failing):
        runner = cluster.start()
    assert runner.proven
    assert (cluster.path / (probe + '.admission')).exists()
    assert probe in cluster.objects
    runner.owner.close()
    cluster.reads = ['MQ==', 'MQ==']
    cluster.start()
    assert not (cluster.path / (probe + '.admission')).exists()
    assert probe not in cluster.objects


def test_failed_probe_deletion_keeps_the_ownership_record(cluster):
    original = Runner.kube

    def failing(self, args, data=None, **kwargs):
        if args[0] == 'delete':
            raise RuntimeError('timed out waiting for the condition')
        return original(self, args, data, **kwargs)

    with patch.object(Runner, 'kube', failing):
        runner = cluster.start()
    assert not runner.proven
    owners = [json.loads(path.read_bytes()) for path in cluster.path.glob('*.admission')]
    assert [owner['pod_uid'] for owner in owners] == [cluster.pods[0]['metadata']['uid']]
    assert owners[0]['name'] == cluster.pods[0]['metadata']['name']


def journaled(cluster, record):
    path = cluster.path / (record['operation_id'] + '.json')
    path.write_text(json.dumps(record))
    return path


def pre_cutover_work(cluster):
    """Work a Runner from before the isolated-profile cutover left behind."""
    document, journal, legacy, tombstone = (str(uuid.uuid4()) for _ in range(4))
    session = str(uuid.uuid4())
    paths = dict(
        # Finished, but its output is still in the old `collector.py` sidecar.
        document=journaled(cluster, dict(operation_id=document, profile='document', status='completed',
                                         executed=True, termination_confirmed=True, output_harvested=False)),
        # A live Journal evaluation session on the old sidecar.
        journal=journaled(cluster, dict(operation_id=journal, profile='journal_eval', status='running',
                                        executed=True, termination_confirmed=False)),
        # A `/v1/operations` result whose receipt nobody has acknowledged yet.
        legacy=journaled(cluster, dict(operation_id=legacy, status='completed', executed=True,
                                       termination_confirmed=True, request={'kind': 'shell'})),
        # An undelivered-cancel refusal ran nothing and holds nothing.
        tombstone=journaled(cluster, dict(operation_id=tombstone, status='cancelled', executed=False,
                                          termination_confirmed=True)),
    )
    paths['session'] = cluster.path / ('session-' + session + '.json')
    paths['session'].write_text(json.dumps(dict(session_id=session, operation_id=journal,
                                                pod_operation=journal, termination_confirmed=False)))
    return paths


def untouched(cluster):
    return patch.multiple(Runner, start=Mock(side_effect=AssertionError('pre-cutover work resumed')),
                          exec_collector=Mock(side_effect=AssertionError('old sidecar called')))


def test_startup_refuses_work_until_the_previous_runner_drains_its_operations(cluster):
    instance = restarted(cluster)
    cluster.events.clear()
    probes = len(cluster.pods)
    paths = pre_cutover_work(cluster)
    before = {name: path.read_bytes() for name, path in paths.items()}
    with untouched(cluster):
        runner = cluster.start()
    assert not runner.proven and not runner.execution_pods.admitted
    assert runner.instance == instance
    error = runner.execution_pods.admission_error
    assert error.startswith('Drain work from before the isolated-profile cutover')
    assert sorted(runner.cutover_pending) == sorted(paths[name].name for name in
                                                    ('document', 'journal', 'legacy', 'session'))
    # No isolation probe ran, and the journal is exactly as the previous Runner left it,
    # so rolling back to it can still stop, harvest and acknowledge everything.
    assert 'exec' not in cluster.events and len(cluster.pods) == probes
    assert {name: path.read_bytes() for name, path in paths.items()} == before
    runner.sweep_uncertain_output()
    assert {name: path.read_bytes() for name, path in paths.items()} == before
    # The Cell must not be stopped as idle while that work is unfinished: each
    # entry counts, including settled operations awaiting harvest or receipt
    # and the session file.
    assert runner.activity()['busy']
    assert runner.activity()['counts']['runner'] == len(runner.cutover_pending)


def test_an_interrupted_drain_is_refused_until_stop_and_receipt_complete(cluster):
    restarted(cluster)
    paths = pre_cutover_work(cluster)

    def update(name, **changes):
        record = json.loads(paths[name].read_bytes())
        paths[name].write_text(json.dumps(record | changes))

    def restart():
        with untouched(cluster):
            runner = cluster.start()
        runner.owner.close()
        cluster.reads = ['MQ==', 'MQ==']
        return runner

    # The previous Runner stopped the session and harvested the document, but the
    # stopped evaluation and the legacy result still wait for their receipts.
    update('journal', status='cancelled', termination_confirmed=True, output_harvested=True,
           result_digest='a' * 64)
    update('session', termination_confirmed=True)
    update('document', output_harvested=True)
    runner = restart()
    assert not runner.proven
    assert sorted(runner.cutover_pending) == sorted([paths['journal'].name, paths['legacy'].name])
    update('journal', acknowledged=True)
    runner = restart()
    assert sorted(runner.cutover_pending) == [paths['legacy'].name]
    update('legacy', acknowledged=True)
    runner = restart()
    assert runner.proven and runner.cutover_pending == []
    assert 'exec' in cluster.events


def replacing(cluster, selected):
    """Another Pod takes the name between our read and our deletion."""
    original = Runner.kube

    def kube(self, args, data=None, **kwargs):
        if args[:2] == ['delete', '--raw'] and selected(args[2].rsplit('/', 1)[1]):
            name = args[2].rsplit('/', 1)[1]
            cluster.deleted.add(name)
            cluster.objects[name] = dict(metadata=dict(name=name, uid='replacement-uid', labels={
                'aidash-sandbox': 'true', 'aidash-area': str(uuid.uuid4())}))
        return original(self, args, data, **kwargs)
    return patch.object(Runner, 'kube', kube)


def test_probe_cleanup_deletes_only_the_pod_it_created(cluster):
    runner = cluster.start()
    assert runner.proven
    assert cluster.preconditions == [(pod['metadata']['name'], pod['metadata']['uid']) for pod in cluster.pods]


def test_probe_cleanup_leaves_a_concurrent_replacement_intact(cluster):
    with replacing(cluster, lambda name: name == cluster.pods[0]['metadata']['name']):
        runner = cluster.start()
    first = cluster.pods[0]['metadata']
    # Our Pod is gone and the replacement keeps its name; the precondition refused it.
    assert cluster.objects[first['name']]['metadata']['uid'] == 'replacement-uid'
    assert (first['name'], first['uid']) in cluster.preconditions
    assert ('retire', first['name']) not in cluster.events
    assert not list(cluster.path.glob('*.admission'))
    assert runner.proven


def test_restart_leaves_a_pod_that_replaced_the_verified_one_intact(cluster):
    instance = restarted(cluster)
    probe = abandoned(cluster, instance)
    with replacing(cluster, lambda name: name == probe):
        cluster.start()
    assert cluster.objects[probe]['metadata']['uid'] == 'replacement-uid'
    assert (probe, 'abandoned-uid') in cluster.preconditions
    assert ('retire', probe) not in cluster.events
    assert not (cluster.path / (probe + '.admission')).exists()


def test_settled_pre_cutover_work_still_keeps_the_cell_busy(cluster):
    restarted(cluster)
    journal, session = str(uuid.uuid4()), str(uuid.uuid4())
    # An acknowledged, frozen evaluation whose session Pod was never stopped.
    journaled(cluster, dict(operation_id=journal, profile='journal_eval', status='completed', executed=True,
                            writer_frozen=True, termination_confirmed=False, output_harvested=True,
                            acknowledged=True))
    (cluster.path / ('session-' + session + '.json')).write_text(json.dumps(dict(
        session_id=session, operation_id=journal, pod_operation=journal, termination_confirmed=False)))
    with untouched(cluster):
        runner = cluster.start()
    assert runner.cutover_pending == ['session-' + session + '.json']
    assert runner.activity()['busy']
