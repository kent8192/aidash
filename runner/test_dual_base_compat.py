"""ADR 0235 across the Runner, Task backend and mounted helper."""
import hashlib
import json
import time
from types import SimpleNamespace
from unittest.mock import Mock

import pytest

from control import Runner, save
from execution_pod import (ExecutionPodController, ExecutionPodError, base_command,
                           execution_manifests, helper_command, network_canary_manifests)
from helper_protocol import validate_manifest, verify_pod
from layer_checkpoint import archive_command
from task_pod_fixtures import settings_for_task
from task_pods import TaskBackend, allocation_key, prepare_node_cache, select_image_source

IMAGE = '/opt/aidash/aidash-pod-helper'
BIN = '/.aidash-helpers/aidash-pod-helper'
PEER = dict(protocol_version='2.5.0', capabilities=[
    'manifest', 'bootstrap', 'prepare', 'supervise', 'stop', 'probe', 'files',
    'guest-exec', 'network-canary', 'checkpoint', 'mcp_session', 'future'])
RUST = dict(runtime_class='runsc', helper_base_abi='rust', helper_image='base@sha256:' + 'c' * 64,
            namespace='sandbox', resolved_image_source='imageVolume')
PYTHON = dict(runtime_class='runsc', helper_base_abi='python', helper_image='base@sha256:' + 'b' * 64,
              namespace='sandbox', resolved_image_source='imageVolume')
SETTINGS = settings_for_task(dict(scratch_space_id='s', image='guest@sha256:' + 'a' * 64,
                                  cpu=2, memory_bytes=2 << 30, capacity_bytes=2 << 30,
                                  docker_enabled=False))
BINDING = SETTINGS['placement']


def running(config):
    claim, pod = execution_manifests(SETTINGS, config)
    digest = hashlib.sha256(json.dumps(pod['spec'], sort_keys=True, separators=(',', ':')).encode())
    pod['metadata'].update(uid='original', annotations={
        'aidash.run/spec-digest': digest.hexdigest(),
        'aidash.run/helper-protocol': config.get('helper_manifest', {}).get('protocol_version', '2.1.0')})
    pod['status'] = dict(phase='Running', containerStatuses=[
        dict(name='execution', imageID=config['helper_image'], state=dict(running={}), ready=True)])
    return claim, pod


@pytest.mark.parametrize('version', ['1.0.0', '2.999.1'])
def test_accept_released_peers_with_extra_fields(version):
    validate_manifest(dict(PEER, protocol_version=version, additive=True))


@pytest.mark.parametrize('version', ['0.9.0', '3.0.0', '2.0', '2.0.0-rc', '2.01.0', '2.4294967296.0'])
def test_incompatible_release_before_launch(version):
    with pytest.raises(ValueError, match='protocol'):
        execution_manifests(SETTINGS, dict(RUST, helper_manifest=dict(PEER, protocol_version=version)))


def test_placement_requires_evidence_and_local_knowledge(monkeypatch):
    undeclared = dict(runtime_class='runsc', helper_image='base@sha256:' + 'b' * 64,
                      namespace='sandbox', resolved_image_source='imageVolume')
    # Unchanged A1 pin without helper_base_abi stays on legacy Python ABI.
    assert execution_manifests(SETTINGS, undeclared)[1]['spec']['initContainers'][0]['command'][0] == 'python3'
    monkeypatch.setenv('AIDASH_HELPER_BASE_ABI', 'python')
    assert execution_manifests(SETTINGS, undeclared)[1]['spec']['initContainers'][0]['command'][0] == 'python3'
    monkeypatch.delenv('AIDASH_HELPER_BASE_ABI')
    monkeypatch.setenv('AIDASH_HELPER_MANIFEST', '{"protocol_version":"1.0.0","capabilities":["manifest"]}')
    with pytest.raises(ValueError, match='capability'):
        execution_manifests(SETTINGS, RUST)
    with pytest.raises(ValueError, match='capability'):
        execution_manifests(SETTINGS, dict(RUST, required_helper_capabilities=['future']))


def test_static_launch_probe_canary_and_offline_reader():
    _, pod = execution_manifests(SETTINGS, RUST)
    init, guest = pod['spec']['initContainers']
    execution, = pod['spec']['containers']
    assert init['command'] == [IMAGE, 'prepare']
    assert guest['command'] == [BIN, 'image-environment']
    assert execution['command'] == [BIN, 'bootstrap']
    assert execution['readinessProbe']['exec']['command'] == [BIN, 'ready']
    _, canary = network_canary_manifests(RUST, 'node', 'a' * 32)
    assert canary['spec']['containers'][0]['command'] == [IMAGE, 'network-canary', 'serve', '18080', '18081', 'a' * 32]
    runner = Mock()
    runner.kube.return_value.returncode = 0
    runner.kube_json.return_value = {'status': {'phase': 'Succeeded'}}
    assert select_image_source(runner, RUST) == 'imageVolume'
    probe = json.loads(runner.kube.call_args_list[0].args[1])
    assert probe['spec']['containers'][0]['command'] == [IMAGE, 'probe', 'image-volume', '/image']
    runner.task_pods.deadlines = {(BINDING['pod_id'], 1): time.time() + 60}
    backend = SimpleNamespace(runner=runner, binding=BINDING, kube=Mock())
    controller = SimpleNamespace(config=dict(RUST, claim_name='claim'), backend=backend,
                                 _get=lambda kind, name: {'spec': {}} if kind == 'pvc' else None)
    with archive_command(controller, 'absent', 'stint') as (args, frame):
        spec = json.loads(backend.kube.call_args_list[0].args[1])['spec']
        assert spec['containers'][0]['command'] == [IMAGE, 'checkpoint', 'wait', '1850']
        assert args[6:9] == [IMAGE, 'checkpoint', 'read-layer']
        assert not frame


@pytest.mark.parametrize('old,new', [(PYTHON, RUST), (RUST, PYTHON)])
def test_deferred_ensure_and_recovery_use_original_abi(tmp_path, old, new):
    claim, pod = running(old)
    name = pod['metadata']['name']
    runner = object.__new__(Runner)
    runner.command, runner.environment = [], {}
    runner.execution_pods = SimpleNamespace(config=new)
    runner.task_pods = SimpleNamespace(deadlines={(BINDING['pod_id'], 1): time.time() + 60})
    runner.kube_json = Mock(return_value=pod)
    runner.kube = Mock(return_value=SimpleNamespace(stdout=json.dumps(dict(PEER, image_changed=False))))
    backend = TaskBackend(runner, BINDING, tmp_path)
    controller = ExecutionPodController(backend, new, admitted=True)
    controller._get = lambda kind, _: pod if kind == 'pod' else claim
    controller._background_hold = Mock(return_value=True)
    controller._crash_capacity = Mock(return_value={})
    path = tmp_path / 'execution-v2-spaces' / (name + '.json')
    path.parent.mkdir(exist_ok=True)
    save(path, dict(admitted_pod_uid='original', scratch_space_id='s'))
    assert controller.ensure(SETTINGS)['pod'] == name
    assert json.loads(path.read_bytes())['base_update_uid'] == 'original'
    # Incompatible evidence prevents further admission but cannot prevent recovery.
    runner.kube.return_value.stdout = '{"protocol_version":"2.0.0","capabilities":[]}'
    if old == RUST:
        with pytest.raises(ExecutionPodError, match='capability'):
            controller.ensure(SETTINGS)
    for op in ('result', 'claim', 'stop', 'supervise', 'probe', 'files', 'chroot', 'checkpoint-layer'):
        launcher = base_command if op == 'checkpoint-layer' else helper_command
        args, frame = backend.prepare_helper_exec(['exec', name, '-c', 'execution', '--', *launcher(op, 'arg')])
        command = args[args.index('--') + 1:]
        if old == RUST:
            assert command[:2] == [BIN, 'fenced-exec']
            assert command[4:] == [BIN, {'chroot': 'guest-exec', 'checkpoint-layer': 'checkpoint'}.get(op, op), 'arg']
            assert frame == b''
        else:
            assert command[0] == '/.aidash-helpers/loader'
            assert command[-2:] == [op, 'arg']
            assert frame.startswith(b'AIDASH-HELPER/1 ') == (op != 'checkpoint-layer')


def test_warm_claim_rechecks_identity_before_cache_or_claim(tmp_path):
    _, pod = running(RUST)
    runner = Mock()
    runner.kube_json.return_value = dict(pod, metadata=dict(pod['metadata'], uid='replacement'))
    runner.kube.return_value.stdout = json.dumps(PEER)
    backend = SimpleNamespace(root=tmp_path, runner=runner, kube_json=Mock(return_value=pod))
    with pytest.raises(ExecutionPodError, match='changed'):
        prepare_node_cache(backend, RUST, pod['metadata']['name'], SETTINGS, Mock())
    runner.kube.assert_called_once_with(['exec', pod['metadata']['name'], '-c', 'execution', '--', BIN, 'manifest'])
    pod['status']['containerStatuses'][0]['imageID'] = PYTHON['helper_image']
    with pytest.raises(ValueError, match='digest'):
        verify_pod(runner, RUST, pod)


def test_guard_reuses_only_recorded_uid_and_image(tmp_path):
    _, pod = running(PYTHON)
    pod['spec']['nodeName'] = 'node'
    runner = object.__new__(Runner)
    runner.execution_pods = SimpleNamespace(config=RUST)
    runner.task_pods = Mock()
    runner.task_pods._bound_pod.return_value = (BINDING, tmp_path / 'placement.json')
    path = tmp_path / allocation_key(BINDING) / 'execution-v2-spaces' / (pod['metadata']['name'] + '.json')
    path.parent.mkdir(parents=True)
    save(path, dict(guard=dict(pod_uid='original', image=PYTHON['helper_image'], epoch=1, cluster_node='node')))
    _, record = runner._execution_pod_guard_record(pod, 'execution', 'container', 1)
    assert record['image'] == PYTHON['helper_image']
    pod['metadata']['uid'] = 'other'
    with pytest.raises(ValueError, match='verified image'):
        runner._execution_pod_guard_record(pod, 'execution', 'container', 1)


def test_static_guard_receipt_only_after_host_proof(tmp_path):
    _, pod = running(RUST)
    pod['metadata']['annotations']['aidash.run/epoch'] = '1'
    pod['spec']['nodeName'] = 'node'
    pod['status'] = dict(initContainerStatuses=[
        dict(name='helpers', containerID='containerd://' + 'a' * 64, state=dict(running={}))])
    events = []
    backend = Mock(root=tmp_path)
    backend.kube.side_effect = lambda args, **kw: events.append(args[5:]) or SimpleNamespace(returncode=0)
    backend.guard_execution_pod.side_effect = lambda *args: events.append('guard') or dict(
        host_tasks=448, guest_processes=128, swap_bytes=0)
    controller = ExecutionPodController(backend, RUST, admitted=True)
    controller._get = lambda kind, _: pod if kind == 'pod' else {'spec': {'volumeName': 'pv'}}
    controller._volume_for_purge = Mock()
    controller._record_volume = Mock()
    controller._record_guard = Mock()
    controller._admit_pod(pod['metadata']['name'], SETTINGS)
    assert events == [[IMAGE, 'prepare', 'guard-waiting'], 'guard', [IMAGE, 'prepare', 'guard-ready', '128']]


def test_rediscovered_helper_mismatch_keeps_lease_but_refuses_readiness(tmp_path):
    from test_contract_fixtures import make_runner, exchange
    from test_task_pod_service import live_pod

    runner = make_runner(tmp_path)
    runner.execution_pods.config.update(RUST, helper_base_abi='rust', helper_manifest=PEER)
    for path in ('/v2/health', '/v3/health'):
        health = json.loads(exchange(runner, path)['wire'])
        assert health['pod_base_abi'] == 'rust'
        assert health['pod_base_capabilities'] == PEER['capabilities']
        assert health['pod_base_protocol_version'] == '2.5.0'
        assert health['helper_protocol_version'] == '2.1.0'
    pod = live_pod(BINDING)
    _, launched = running(RUST)
    pod['spec']['containers'] = launched['spec']['containers']
    pod['status']['containerStatuses'] = launched['status']['containerStatuses']
    runner.task_pods.controller(BINDING)
    save(runner.task_pods.root / BINDING['pod_id'] / 'placement.json', BINDING)
    runner.kube_json = Mock(return_value=pod)
    for peer, ready in [(dict(PEER, capabilities=['manifest']), False), (PEER, True)]:
        runner.kube.return_value.stdout = json.dumps(peer)
        runner.task_pods.renewals({'items': [pod]})
        runner.task_pods.wait_helper_verifications()
        rows = runner.task_pods.renewals({'items': [pod]})['pods']
        assert len(rows) == 1 and rows[0]['ready'] is ready
        runner.task_pods.wait_helper_verifications()


@pytest.mark.parametrize('old,new', [(PYTHON, RUST), (RUST, PYTHON)])
def test_server_window_survives_restart_and_fences_only_the_observed_pod(tmp_path, old, new):
    from test_contract_fixtures import exchange
    from test_task_pod_service import live_pod

    pod = live_pod(BINDING)
    _, launched = running(old)
    pod['spec']['containers'] = launched['spec']['containers']
    pod['status']['containerStatuses'] = launched['status']['containerStatuses']
    uid = pod['metadata']['uid']
    scratch = allocation_key(BINDING)

    def restart(config):
        from task_pods import TaskPods
        runner = object.__new__(Runner)
        runner.command, runner.environment = [], {}
        runner.root, runner.token = tmp_path, 'fixture'
        runner.execution_pods = SimpleNamespace(admitted=True, config=config)
        runner.task_pods = TaskPods(runner)
        runner.kube = Mock()
        runner.kube_json = Mock(return_value=pod)
        runner.kube.return_value.stdout = json.dumps(PEER)
        return runner

    def observe(runner):
        runner.task_pods.renewals({'items': [pod]})
        runner.task_pods.wait_helper_verifications()
        runner.task_pods.last_renewals = runner.task_pods.renewals({'items': [pod]})
        row, = json.loads(exchange(runner, '/v3/task-pods/leases')['wire'])['pods']
        health, = json.loads(exchange(runner, '/v3/health')['wire'])['pod_bases']
        assert health == dict(row['base'], pod_id=BINDING['pod_id'], generation=1)
        return row['base']

    def confirm(runner, decision, generation=1):
        exchange(runner, '/v3/task-pods/leases/confirm', dict(expires_at=int(time.time()) + 25,
                 pods=[dict(pod_id=BINDING['pod_id'], generation=generation, base_update=decision)]))

    runner = restart(new)
    folder = runner.task_pods.root / BINDING['pod_id']
    folder.mkdir()
    save(folder / 'placement.json', BINDING)
    now = int(time.time())
    operation = BINDING['task_id']
    journal = folder / scratch / 'execution-v2' / (operation + '.json')
    journal.parent.mkdir(parents=True)
    save(journal, dict(operation_id=operation, pod_uid=uid, scratch_space_id=scratch,
                       status='running', kind='shell', background=True, time_limited=True,
                       running_at=now, timeout_seconds=7200, stop_pending=True))
    base = observe(runner)
    assert base['pod_uid'] == uid and base['base_digest'] == old['helper_image'].split('@')[1]
    assert base['compatibility_status'] == 'compatible' and base['update_pending']
    assert base['live_processes'] == [dict(operation_id=operation, background=True, deadline=now + 7200)]
    # The server already saw this UID before this Runner came up.
    decision = dict(pod_uid=uid, first_update_detected_at=now - 86300,
                    update_deadline=now + 100, replace=False)
    confirm(runner, decision)
    runner = restart(dict(new, helper_image='next@sha256:' + 'd' * 64))
    confirm(runner, dict(decision, update_deadline=now + 86400, first_update_detected_at=now))
    base = observe(runner)
    assert (base['first_update_detected_at'], base['update_deadline']) == (now - 86300, now + 100)
    controller = runner.task_pods.controller(BINDING)
    assert not controller._pod_update_due(scratch, pod, now + 99)
    assert controller._pod_update_due(scratch, pod, now + 100)
    confirm(runner, dict(decision, pod_uid=BINDING['pod_id'], replace=True))
    confirm(runner, dict(decision, replace=True), generation=2)
    assert controller.backend.stop_target() is None
    runner = restart(dict(new, base_apply_immediately=True))
    assert observe(runner)['immediate_update_requested']
    confirm(runner, dict(decision, replace=True))
    controller = restart(new).task_pods.controller(BINDING)
    assert controller.backend.stop_target()['reason'] == 'pod_updated'
    assert json.loads(journal.read_bytes())['stop_pending']


def test_unchanged_a1_python_pin_upgrade_and_paired_rust_transition(tmp_path):
    from test_task_pod_service import live_pod
    from task_pods import TaskPods

    a1_values = dict(runtime_class='runsc', helper_image=PYTHON['helper_image'],
                     namespace='sandbox', resolved_image_source='imageVolume')
    # Launching with an unchanged A1 config (helper_image pinned, no helper_base_abi) stays on Python.
    _, py_pod = running(a1_values)
    assert py_pod['spec']['initContainers'][0]['command'][0] == 'python3'
    live = live_pod(BINDING)
    live['spec']['containers'] = py_pod['spec']['containers']
    live['status']['containerStatuses'] = py_pod['status']['containerStatuses']
    uid = live['metadata']['uid']
    scratch = allocation_key(BINDING)

    def make_runner(config):
        r = object.__new__(Runner)
        r.command, r.environment = [], {}
        r.root, r.token = tmp_path, 'fixture'
        r.execution_pods = SimpleNamespace(admitted=True, config=config)
        r.task_pods = TaskPods(r)
        r.kube = Mock()
        r.kube_json = Mock(return_value=live)
        return r

    runner = make_runner(a1_values)
    folder = runner.task_pods.root / BINDING['pod_id']
    folder.mkdir()
    save(folder / 'placement.json', BINDING)
    now = int(time.time())
    journal = folder / scratch / 'execution-v2' / (BINDING['task_id'] + '.json')
    journal.parent.mkdir(parents=True)
    save(journal, dict(operation_id=BINDING['task_id'], pod_uid=uid, scratch_space_id=scratch,
                       status='running', kind='shell', background=True, time_limited=True,
                       running_at=now, timeout_seconds=7200))
    # Incumbent Python Pod on the unchanged A1 pin stays compatible and ready (not an ABI mismatch).
    row, = runner.task_pods.renewals({'items': [live]})['pods']
    assert row['ready'] is True
    assert row['base']['compatible'] is True and row['base']['update_pending'] is False
    # Explicitly pairing the Rust digest + helper_base_abi='rust' marks update_pending without incompatibility.
    runner = make_runner(RUST)
    row, = runner.task_pods.renewals({'items': [live]})['pods']
    assert row['ready'] is True
    assert row['base']['compatible'] is True and row['base']['update_pending'] is True
    # Replacement launch uses the static Rust binary while incumbent supervision keeps Python ABI.
    _, replacement = execution_manifests(SETTINGS, RUST)
    assert replacement['spec']['initContainers'][0]['command'] == [IMAGE, 'prepare']
    args, frame = runner.prepare_helper_exec(
        ['exec', live['metadata']['name'], '-c', 'execution', '--', *helper_command('result', 'op')])
    assert frame.startswith(b'AIDASH-HELPER/1 ')
    assert args[-2:] == ['result', 'op']


def test_stalled_static_pod_does_not_block_sibling_renewals_and_replacement_resets_readiness(tmp_path):
    import threading
    from test_contract_fixtures import make_runner
    from test_task_pod_service import live_pod

    runner = make_runner(tmp_path)
    runner.execution_pods.config.update(RUST)
    delayed_binding = dict(BINDING, pod_id='11111111-1111-4111-8111-111111111111',
                           layer_id='11111111-1111-4111-8111-111111111112',
                           task_id='11111111-1111-4111-8111-111111111113',
                           scratch_space_id='11111111-1111-4111-8111-111111111114')
    healthy_binding = dict(BINDING, pod_id='22222222-2222-4222-8222-222222222221',
                           layer_id='22222222-2222-4222-8222-222222222222',
                           task_id='22222222-2222-4222-8222-222222222223',
                           scratch_space_id='22222222-2222-4222-8222-222222222224')
    _, launched = running(RUST)
    delayed_pod = live_pod(delayed_binding)
    delayed_pod['metadata']['uid'] = 'delayed-uid-1'
    delayed_pod['spec']['containers'] = launched['spec']['containers']
    delayed_pod['status']['containerStatuses'] = launched['status']['containerStatuses']
    healthy_pod = live_pod(healthy_binding)
    healthy_pod['metadata']['uid'] = 'healthy-uid-1'
    healthy_pod['spec']['containers'] = launched['spec']['containers']
    healthy_pod['status']['containerStatuses'] = launched['status']['containerStatuses']
    for binding in (delayed_binding, healthy_binding):
        runner.task_pods.controller(binding)
        save(runner.task_pods.root / binding['pod_id'] / 'placement.json', binding)

    delayed_name = delayed_pod['metadata']['name']
    healthy_name = healthy_pod['metadata']['name']
    gate = threading.Event()
    pods_by_name = {delayed_name: delayed_pod, healthy_name: healthy_pod}

    def fake_kube(args, **kwargs):
        if args[1] == delayed_name:
            gate.wait(timeout=5)
        return SimpleNamespace(returncode=0, stdout=json.dumps(PEER))

    runner.kube = Mock(side_effect=fake_kube)
    runner.kube_json = Mock(side_effect=lambda args: pods_by_name[args[2]])

    started = time.monotonic()
    first = runner.task_pods.renewals({'items': [delayed_pod, healthy_pod]})['pods']
    assert time.monotonic() - started < 1.0
    assert {r['pod_id']: r['ready'] for r in first} == {
        delayed_binding['pod_id']: False,
        healthy_binding['pod_id']: False,
    }
    # Wait for only the healthy sibling to finish while the delayed Pod stays blocked.
    deadline = time.monotonic() + 3.0
    while time.monotonic() < deadline:
        tick = runner.task_pods.renewals({'items': [delayed_pod, healthy_pod]})['pods']
        states = {r['pod_id']: r['ready'] for r in tick}
        if states[healthy_binding['pod_id']]:
            break
        time.sleep(0.02)
    assert states[healthy_binding['pod_id']] is True
    assert states[delayed_binding['pod_id']] is False
    gate.set()
    runner.task_pods.wait_helper_verifications()
    after = {r['pod_id']: r['ready'] for r in runner.task_pods.renewals({'items': [delayed_pod, healthy_pod]})['pods']}
    assert after == {delayed_binding['pod_id']: True, healthy_binding['pod_id']: True}

    # Replacing the delayed Pod with a new UID must not inherit prior readiness.
    gate.clear()
    replaced = json.loads(json.dumps(delayed_pod))
    replaced['metadata']['uid'] = 'delayed-uid-2'
    pods_by_name[delayed_name] = replaced
    journal = runner.task_pods.root / delayed_binding['pod_id'] / allocation_key(delayed_binding)
    (journal / 'incarnation').write_text('delayed-uid-2')
    next_tick = {r['pod_id']: r['ready'] for r in runner.task_pods.renewals({'items': [replaced, healthy_pod]})['pods']}
    assert next_tick[healthy_binding['pod_id']] is True
    assert next_tick[delayed_binding['pod_id']] is False
    gate.set()
    runner.task_pods.wait_helper_verifications()


def test_health_returns_structured_failure_on_bad_release_and_keeps_recovery_working(tmp_path):
    from test_contract_fixtures import make_runner, exchange

    runner = make_runner(tmp_path)
    runner.execution_pods.admitted = False
    runner.execution_pods.admission_error = None
    runner.execution_pods.config.update(
        helper_base_abi='rust', helper_manifest={'protocol_version': '1.0.0', 'capabilities': ['manifest']})
    for path in ('/v2/health', '/v3/health'):
        response = exchange(runner, path)
        body = json.loads(response['wire'])
        assert body['verified'] is False
        assert 'capability' in body['error'].lower()
        assert body['helper_release_error'] == body['error']
        assert body['capabilities'] == []
        assert body['pod_base_protocol_version'] is None
        assert body['pod_base_capabilities'] == []
    # Already-admitted work can still be read/stopped via its original Pod ABI.
    _, pod = running(PYTHON)
    runner.kube_json = Mock(return_value=pod)
    args, frame = runner.prepare_helper_exec(
        ['exec', pod['metadata']['name'], '-c', 'execution', '--', *helper_command('stop', 'op-1')])
    assert frame.startswith(b'AIDASH-HELPER/1 ')
    assert args[-2:] == ['stop', 'op-1']


def test_verify_pod_accepts_resolved_multiarch_platform_image_id():
    index_digest = 'sha256:' + 'c' * 64
    platform_digest = 'sha256:' + 'd' * 64
    _, pod = running(RUST)
    pod['status']['containerStatuses'][0]['image'] = f'base@{index_digest}'
    pod['status']['containerStatuses'][0]['imageID'] = f'docker-pullable://base@{platform_digest}'
    runner = Mock()
    runner.kube.return_value.stdout = json.dumps(PEER)
    runner.kube_json.return_value = pod
    assert verify_pod(runner, RUST, pod) == '2.5.0'
    # Explicit allowlist rejects unlisted platform digests and accepts listed ones.
    with pytest.raises(ValueError, match='digest'):
        verify_pod(runner, dict(RUST, helper_image_digests={RUST['helper_image']: ['sha256:' + 'e' * 64]}), pod)
    assert verify_pod(runner, dict(RUST, helper_image_digests={RUST['helper_image']: [platform_digest]}), pod) == '2.5.0'
    # Different repository or mismatched status.image is rejected.
    wrong_repo = json.loads(json.dumps(pod))
    wrong_repo['status']['containerStatuses'][0]['imageID'] = f'other@{platform_digest}'
    with pytest.raises(ValueError, match='digest'):
        verify_pod(runner, RUST, wrong_repo)
    wrong_status = json.loads(json.dumps(pod))
    wrong_status['status']['containerStatuses'][0]['image'] = PYTHON['helper_image']
    with pytest.raises(ValueError, match='digest'):
        verify_pod(runner, RUST, wrong_status)


def test_python_cell_uses_guest_python_on_rust_pod(tmp_path):
    _, rust_target = running(RUST)
    _, py_target = running(PYTHON)
    for target, expect_guest in [(rust_target, True), (py_target, False)]:
        backend = Mock(root=tmp_path, config={})
        controller = ExecutionPodController(backend, RUST if expect_guest else PYTHON, admitted=True)
        controller._get = lambda kind, _, p=target: p if kind == 'pod' else None
        controller._start_python = Mock(return_value={'operation_id': 'sess', 'socket_path': '/run/aidash/sess.sock'})
        submitted = []
        controller.submit_command = Mock(
            side_effect=lambda cmd, out=submitted, **kw: out.append(cmd) or {'status': 'completed'})
        controller._python_cell({
            'operation_id': '11111111-1111-4111-8111-111111111111',
            'scratch_space_id': 's',
            'run_id': 'r',
            'code': 'print(1)',
        })
        assert len(submitted) == 1
        code = submitted[0]['code']
        if expect_guest:
            assert code.startswith('python3 -I -c ')
            assert '/.aidash-helpers/loader' not in code
        else:
            assert '/.aidash-helpers/loader' in code


def test_helper_verification_recovers_after_prestart_oserror_while_sibling_renews(tmp_path):
    from test_contract_fixtures import make_runner
    from test_task_pod_service import live_pod

    runner = make_runner(tmp_path)
    runner.execution_pods.config.update(RUST)
    flaky_binding = dict(BINDING, pod_id='33333333-3333-4333-8333-333333333331',
                         layer_id='33333333-3333-4333-8333-333333333332',
                         task_id='33333333-3333-4333-8333-333333333333',
                         scratch_space_id='33333333-3333-4333-8333-333333333334')
    healthy_binding = dict(BINDING, pod_id='44444444-4444-4444-8444-444444444441',
                           layer_id='44444444-4444-4444-8444-444444444442',
                           task_id='44444444-4444-4444-8444-444444444443',
                           scratch_space_id='44444444-4444-4444-8444-444444444444')
    _, launched = running(RUST)
    flaky_pod = live_pod(flaky_binding)
    flaky_pod['metadata']['uid'] = 'flaky-uid-1'
    flaky_pod['spec']['containers'] = launched['spec']['containers']
    flaky_pod['status']['containerStatuses'] = launched['status']['containerStatuses']
    healthy_pod = live_pod(healthy_binding)
    healthy_pod['metadata']['uid'] = 'healthy-uid-2'
    healthy_pod['spec']['containers'] = launched['spec']['containers']
    healthy_pod['status']['containerStatuses'] = launched['status']['containerStatuses']
    for binding in (flaky_binding, healthy_binding):
        runner.task_pods.controller(binding)
        save(runner.task_pods.root / binding['pod_id'] / 'placement.json', binding)

    flaky_name = flaky_pod['metadata']['name']
    healthy_name = healthy_pod['metadata']['name']
    pods_by_name = {flaky_name: flaky_pod, healthy_name: healthy_pod}
    attempts = {'flaky': 0}

    def fake_kube(args, **kwargs):
        if args[1] == flaky_name:
            attempts['flaky'] += 1
            if attempts['flaky'] == 1:
                raise OSError(24, 'Too many open files')
        return SimpleNamespace(returncode=0, stdout=json.dumps(PEER))

    runner.kube = Mock(side_effect=fake_kube)
    runner.kube_json = Mock(side_effect=lambda args: pods_by_name[args[2]])

    # First renewal triggers initial verification: flaky fails with pre-start OSError, healthy succeeds.
    first = {r['pod_id']: r['ready'] for r in runner.task_pods.renewals({'items': [flaky_pod, healthy_pod]})['pods']}
    assert first == {flaky_binding['pod_id']: False, healthy_binding['pod_id']: False}
    runner.task_pods.wait_helper_verifications()
    assert runner.task_pods.helper_verify_futures == {}

    # Second renewal keeps flaky fail-closed while queuing a retry on the same Pod UID; healthy renews ready.
    second = {r['pod_id']: r['ready'] for r in runner.task_pods.renewals({'items': [flaky_pod, healthy_pod]})['pods']}
    assert second == {flaky_binding['pod_id']: False, healthy_binding['pod_id']: True}
    runner.task_pods.wait_helper_verifications()
    assert runner.task_pods.helper_verify_futures == {}

    # Third renewal observes the recovered verification for the same Pod UID alongside the healthy sibling.
    third = {r['pod_id']: r['ready'] for r in runner.task_pods.renewals({'items': [flaky_pod, healthy_pod]})['pods']}
    assert third == {flaky_binding['pod_id']: True, healthy_binding['pod_id']: True}
    assert attempts['flaky'] == 2
    assert (runner.task_pods.root / flaky_binding['pod_id'] / allocation_key(flaky_binding)).exists()


def test_capability_setup_scripts_pair_rust_abi_and_avoid_scratch_python_gateway():
    from pathlib import Path
    from helper_protocol import release

    root = Path(__file__).resolve().parents[1]
    pod_script = (root / 'scripts' / 'setup-capability-test-pods.sh').read_text()
    assert '--image="$helper"' not in pod_script
    assert 'gateway_image=$(jq -er \'.runner.image\' "$state/private/profile.json")' in pod_script
    assert '--image="$gateway_image"' in pod_script
    assert 'helper_base_abi:"rust"' in pod_script

    runtime_script = (root / 'scripts' / 'setup-capability-runtime.py').read_text()
    assert "'--helper-base-abi'" in runtime_script
    assert "'helper_base_abi': args.helper_base_abi" in runtime_script
    # Emitted config resolves to Rust ABI while an omitted-ABI legacy pin remains Python.
    assert release({'helper_image': RUST['helper_image'], 'helper_base_abi': 'rust'})[0] == 'rust'
    assert release({'helper_image': PYTHON['helper_image']})[0] == 'python'
