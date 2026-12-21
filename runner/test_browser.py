"""Runner browser dispatch, handovers and Pod wiring."""
import json
from pathlib import Path
import subprocess
import tempfile
from types import SimpleNamespace
import unittest
from uuid import uuid4

import execution_pod
from sandbox_test_binary import sandbox_binary
from execution_pod import (ExecutionPodController, ExecutionPodError,
                           preview_ingress_from_legacy, v2_preview_ingress)

from task_pod_fixtures import execution_manifests

RUN = 'a1b2c3d4-0000-4000-8000-000000000001'
OPERATION = '11111111-1111-4111-8111-111111111111'


def test_browser_control_dispatch(monkeypatch):
    session_cmd = execution_pod.browser_command('session')
    assert session_cmd[:2] == ('/bin/sh', '-c')
    assert '/opt/aidash/aidash-sandbox-tools browser session' in session_cmd[2]
    monkeypatch.setattr(execution_pod, 'SANDBOX_TOOLS', sandbox_binary())
    run = str(uuid4())

    def ctl(action, request=None):
        return subprocess.run([*execution_pod.browser_command('ctl'), action, run],
                              input=json.dumps(request).encode(), capture_output=True, timeout=5)

    try:
        assert ctl('prepare', {'token': 'invalid', 'handover_port': 6080}).returncode != 0
        result = ctl('prepare', {'token': 'a' * 43, 'handover_port': 6080, 'storage_state': {}})
        result.check_returncode()
        assert json.loads(result.stdout) == {'prepared': True}
        assert not result.stderr
    finally:
        assert json.loads(ctl('cleanup').stdout) == {'cleaned': True}


class FakeBackend:
    def __init__(self, root):
        self.root = Path(root)
        self.calls = []

    def kube(self, arguments, data=None, timeout=45, check=True):
        self.calls.append((arguments, data))
        return SimpleNamespace(returncode=0, stdout=b'{}', stderr=b'')


def controller(tmp, pod_ip='10.1.2.3', uid='uid-1'):
    backend = FakeBackend(tmp)
    pods = ExecutionPodController(backend, {'handover_port': 6080}, admitted=True)
    pods._get = lambda kind, name: ({'metadata': {'uid': uid}, 'status': {'podIP': pod_ip, 'phase': 'Running'}}
                                    if kind == 'pod' else None)
    return pods


def link(pods, record):
    (pods.backend.root / 'browser-runs').mkdir(parents=True, exist_ok=True)
    (pods.backend.root / 'browser-runs' / (RUN + '.json')).write_text(json.dumps(
        {'operation_id': OPERATION, 'scratch_space_id': 'space-1'}))
    pods._read_command = lambda operation: record


RECORD = {'operation_id': OPERATION, 'scratch_space_id': 'space-1', 'run_id': RUN, 'kind': 'mcp_session',
          'status': 'running', 'pod': 'scratch-x', 'pod_uid': 'uid-1'}


class BrowserEndpointTest(unittest.TestCase):
    def test_start_validates_before_touching_the_pod(self):
        with tempfile.TemporaryDirectory() as tmp:
            pods = controller(tmp)
            good = {'operation_id': OPERATION, 'scratch_space_id': 'space-1', 'run_id': RUN,
                    'proxy_credential': 'cred_1', 'storage_state': None}
            for change in ({'run_id': '../x'}, {'run_id': 'a b'}, {'proxy_credential': None},
                           {'proxy_credential': 'bad cred'}, {'storage_state': []}, {'scratch_space_id': ''},
                           {'operation_id': 'not-a-uuid'}):
                with self.subTest(change=change), self.assertRaises(ValueError):
                    pods.start_browser({**good, **change})
            self.assertEqual(pods.backend.calls, [])

    def test_call_validates_tool_arguments_and_timeout(self):
        with tempfile.TemporaryDirectory() as tmp:
            pods = controller(tmp)
            link(pods, RECORD)
            for bad in ({'tool': 'shell'}, {'tool': 'browser_../x'}, {'tool': 'browser_click', 'arguments': []},
                        {'tool': 'browser_click', 'timeout_seconds': 0}, {'tool': 7}):
                with self.subTest(bad=bad), self.assertRaises(ValueError):
                    pods.call_browser({'run_id': RUN, **bad})

    def test_call_without_a_browser_is_unavailable(self):
        with tempfile.TemporaryDirectory() as tmp:
            pods = controller(tmp)
            with self.assertRaises(ExecutionPodError) as caught:
                pods.call_browser({'run_id': RUN, 'tool': 'browser_snapshot', 'arguments': {}})
            self.assertEqual(caught.exception.code, 'browser_not_started')

    def test_a_dead_browser_is_unavailable_and_both_codes_are_404(self):
        with tempfile.TemporaryDirectory() as tmp:
            pods = controller(tmp)
            link(pods, {**RECORD, 'status': 'stopped'})
            with self.assertRaises(ExecutionPodError) as caught:
                pods.call_browser({'run_id': RUN, 'tool': 'browser_snapshot', 'arguments': {}})
            self.assertEqual(caught.exception.code, 'browser_unavailable')

    def test_start_is_idempotent_while_the_browser_runs(self):
        with tempfile.TemporaryDirectory() as tmp:
            pods = controller(tmp)
            link(pods, RECORD)
            answer = {'handover_port': 6080, 'handover_token': 'T' * 43, 'display': ':100'}
            (pods.backend.root / 'browser-runs' / (RUN + '.json')).write_text(json.dumps(
                {'operation_id': OPERATION, 'scratch_space_id': 'space-1', **answer}))
            request = {'operation_id': OPERATION, 'scratch_space_id': 'space-1', 'run_id': RUN,
                       'proxy_credential': 'cred_1', 'storage_state': {'cookies': [], 'origins': []}}
            self.assertEqual(pods.start_browser(request), answer)
            self.assertEqual(pods.backend.calls, [])

    def test_stopping_the_runs_sessions_forgets_its_browser(self):
        with tempfile.TemporaryDirectory() as tmp:
            pods = controller(tmp)
            link(pods, RECORD)
            pods._stop_run = lambda *a, **k: {'stopped': True}
            self.assertEqual(pods.stop_sessions('space-1', RUN), {'stopped': True})
            self.assertFalse((pods.backend.root / 'browser-runs' / (RUN + '.json')).exists())

    def test_missing_browser_binary_fails_without_retry(self):
        with tempfile.TemporaryDirectory() as tmp:
            pods = controller(tmp)
            link(pods, RECORD)
            calls = []

            def missing(arguments, **kwargs):
                calls.append(arguments)
                return SimpleNamespace(returncode=127, stdout=b'', stderr=b'not found')

            pods.backend.kube = missing
            with self.assertRaises(ExecutionPodError) as caught:
                pods.call_browser({'run_id': RUN, 'tool': 'browser_snapshot', 'arguments': {}})
            self.assertEqual(caught.exception.code, 'browser_call_failed')
            [command] = calls
            self.assertEqual(command[-4:-1], ['browser', 'call', RUN])

    def test_incumbent_python_browser_survives_controller_replacement_for_export_and_stop(self):
        # Simulate an incumbent Pod running the legacy Python browser wrapper without aidash-sandbox-tools.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            legacy_dir = root / 'legacy-browser'
            legacy_dir.mkdir()
            invocations = root / 'invocations.log'
            (legacy_dir / 'ctl.py').write_text(
                'import json, sys\n'
                f'open({str(invocations)!r}, "a").write(" ".join(sys.argv[1:]) + "\\n")\n'
                'action = sys.argv[1]\n'
                'if action == "state":\n'
                '    print(json.dumps({"storage_state": {"cookies": [{"name": "s", "value": "v"}]}}))\n'
                'elif action == "cleanup":\n'
                '    print(json.dumps({"cleaned": True}))\n'
                'elif action == "call":\n'
                '    sys.exit(1)\n'
            )
            orig_tools, orig_dir = execution_pod.SANDBOX_TOOLS, execution_pod.BROWSER_DIR
            execution_pod.SANDBOX_TOOLS = str(root / 'missing-sandbox-tools')
            execution_pod.BROWSER_DIR = str(legacy_dir)
            try:
                # Fresh controller instance replaces the prior controller while the incumbent Pod stays alive.
                pods = controller(tmp)
                link(pods, RECORD)
                kube_calls = []

                def exec_in_guest(arguments, data=None, timeout=45, check=True):
                    kube_calls.append(arguments)
                    idx = arguments.index('/bin/sh')
                    result = subprocess.run(arguments[idx:], input=data, capture_output=True, timeout=5)
                    return SimpleNamespace(returncode=result.returncode, stdout=result.stdout, stderr=result.stderr)

                pods.backend.kube = exec_in_guest
                stopped = []
                pods.stop_background = lambda op: stopped.append(op)

                # Failing tool call on incumbent Pod must not retry or duplicate the call.
                with self.assertRaises(ExecutionPodError) as caught:
                    pods.call_browser({'run_id': RUN, 'tool': 'browser_click', 'arguments': {}})
                self.assertEqual(caught.exception.code, 'browser_call_failed')
                self.assertEqual(len(kube_calls), 1)
                self.assertEqual(invocations.read_text().splitlines(), [f'call {RUN} 120'])

                # Storage state export and browser stop/cleanup both work against the incumbent Python wrapper.
                exported = pods.browser_state(RUN)
                self.assertEqual(exported, {'storage_state': {'cookies': [{'name': 's', 'value': 'v'}]}})
                final_state = pods.stop_browser(RUN)
                self.assertEqual(final_state, {'storage_state': {'cookies': [{'name': 's', 'value': 'v'}]}})
                self.assertEqual(stopped, [OPERATION])
                self.assertIn(f'cleanup {RUN}', invocations.read_text().splitlines())
            finally:
                execution_pod.SANDBOX_TOOLS = orig_tools
                execution_pod.BROWSER_DIR = orig_dir

    def test_call_returns_content_and_error_flag_through_ctl(self):
        with tempfile.TemporaryDirectory() as tmp:
            pods = controller(tmp)
            link(pods, RECORD)
            pods.backend.kube = lambda arguments, data=None, timeout=45, check=True: SimpleNamespace(
                returncode=0, stdout=json.dumps({'content': [{'type': 'text', 'text': 'hi'}], 'is_error': False}).encode())
            self.assertEqual(pods.call_browser({'run_id': RUN, 'tool': 'browser_snapshot', 'arguments': {}}),
                             {'content': [{'type': 'text', 'text': 'hi'}], 'is_error': False})

    def test_state_and_stop_return_the_storage_state_and_stop_never_logs_it(self):
        with tempfile.TemporaryDirectory() as tmp:
            pods = controller(tmp)
            link(pods, RECORD)
            state = {'cookies': [{'name': 'sid', 'value': 'SECRET-VALUE'}], 'origins': []}
            pods.backend.kube = lambda arguments, data=None, timeout=45, check=True: SimpleNamespace(
                returncode=0, stdout=json.dumps({'storage_state': state}).encode())
            stopped = []
            pods.stop_background = lambda operation: stopped.append(operation)
            self.assertEqual(pods.browser_state(RUN), {'storage_state': state})
            self.assertEqual(pods.stop_browser(RUN), {'storage_state': state})
            self.assertEqual(stopped, [OPERATION])
            self.assertFalse((pods.backend.root / 'browser-runs' / (RUN + '.json')).exists())
            self.assertEqual(pods.stop_browser(RUN), {'storage_state': None})  # idempotent

    def test_an_unconfirmed_stop_keeps_the_browser_for_a_later_stop(self):
        with tempfile.TemporaryDirectory() as tmp:
            pods = controller(tmp)
            link(pods, RECORD)
            pods.backend.kube = lambda *a, **k: SimpleNamespace(returncode=1, stdout=b'', stderr=b'')

            def fails(operation):
                raise ExecutionPodError('stop_failed', 'Could not stop background process')
            pods.stop_background = fails
            with self.assertRaises(ExecutionPodError) as caught:
                pods.stop_browser(RUN)
            self.assertEqual(caught.exception.code, 'stop_failed')
            self.assertTrue((pods.backend.root / 'browser-runs' / (RUN + '.json')).exists())

    def test_a_browser_already_gone_counts_as_stopped(self):
        with tempfile.TemporaryDirectory() as tmp:
            pods = controller(tmp)
            link(pods, RECORD)
            pods.backend.kube = lambda *a, **k: SimpleNamespace(returncode=1, stdout=b'', stderr=b'')

            def gone(operation):
                raise ExecutionPodError('pod_interrupted', 'The original Execution Pod is unavailable')
            pods.stop_background = gone
            self.assertEqual(pods.stop_browser(RUN), {'storage_state': None})
            self.assertFalse((pods.backend.root / 'browser-runs' / (RUN + '.json')).exists())

    def test_a_retried_start_while_one_runs_starts_no_second_browser(self):
        with tempfile.TemporaryDirectory() as tmp:
            pods = controller(tmp)
            pods.browser_starts.add(RUN)
            request = {'operation_id': OPERATION, 'scratch_space_id': 'space-1', 'run_id': RUN,
                       'proxy_credential': 'cred_1', 'storage_state': None}
            with self.assertRaises(ExecutionPodError) as caught:
                pods.start_browser(request)
            self.assertEqual(caught.exception.code, 'browser_starting')
            self.assertEqual(pods.backend.calls, [])
            self.assertIn(RUN, pods.browser_starts)  # the running start still owns it

    def test_a_half_started_browser_no_start_owns_is_replaced(self):
        with tempfile.TemporaryDirectory() as tmp:
            pods = controller(tmp)
            link(pods, RECORD)  # linked and running, but without the answer of a finished start
            abandoned = []
            pods._abandon_browser = lambda run, operation: abandoned.append(operation)
            pods.submit_command = lambda *a, **k: (_ for _ in ()).throw(ExecutionPodError('stop', 'here'))
            fresh = '22222222-2222-4222-8222-222222222222'
            with self.assertRaises(ExecutionPodError):
                pods.start_browser({'operation_id': fresh, 'scratch_space_id': 'space-1', 'run_id': RUN,
                                    'proxy_credential': 'cred_1', 'storage_state': None})
            self.assertEqual(abandoned, [OPERATION])
            self.assertNotIn(RUN, pods.browser_starts)

    def test_state_export_failure_is_generic(self):
        with tempfile.TemporaryDirectory() as tmp:
            pods = controller(tmp)
            link(pods, RECORD)
            pods.backend.kube = lambda *a, **k: SimpleNamespace(returncode=1, stdout=b'SECRET-VALUE', stderr=b'SECRET-VALUE')
            with self.assertRaises(ExecutionPodError) as caught:
                pods.browser_state(RUN)
            self.assertNotIn('SECRET', caught.exception.message)

    def test_address_is_the_pod_ip_only_while_this_run_has_a_browser_there(self):
        with tempfile.TemporaryDirectory() as tmp:
            pods = controller(tmp)
            with self.assertRaises(ExecutionPodError) as caught:
                pods.browser_address('space-1', RUN)
            self.assertEqual(caught.exception.code, 'browser_not_started')
            link(pods, RECORD)
            self.assertEqual(pods.browser_address('space-1', RUN), {'address': '10.1.2.3'})
            with self.assertRaises(ExecutionPodError):
                pods.browser_address('space-2', RUN)
            link(pods, {**RECORD, 'status': 'completed'})
            with self.assertRaises(ExecutionPodError):
                pods.browser_address('space-1', RUN)
            link(pods, RECORD)
            pods._get = lambda kind, name: {'metadata': {'uid': 'other'}, 'status': {'podIP': '10.9.9.9'}}
            with self.assertRaises(ExecutionPodError):
                pods.browser_address('space-1', RUN)

    def test_address_unavailable_is_http_404(self):
        source = (Path(__file__).parent / 'control.py').read_text()
        self.assertIn("'browser_unavailable', 'browser_not_started')", source)
        self.assertIn("'/v2/browser/address'", source)


class PodWiringTest(unittest.TestCase):
    def test_the_pod_mounts_512_mib_of_memory_at_dev_shm(self):
        settings = {'scratch_space_id': 's', 'image': 'image@sha256:' + 'a' * 64, 'cpu': 2,
                    'memory_bytes': 2 << 30, 'capacity_bytes': 2 << 30, 'docker_enabled': False}
        config = {'runtime_class': 'gvisor', 'helper_image': 'helper@sha256:' + 'b' * 64, 'namespace': 'sandbox'}
        _, pod = execution_manifests(settings, config)
        mount = next(m for m in pod['spec']['containers'][0]['volumeMounts'] if m['mountPath'] == '/dev/shm')
        volume = next(v for v in pod['spec']['volumes'] if v['name'] == mount['name'])
        self.assertEqual(volume['emptyDir'], {'medium': 'Memory', 'sizeLimit': str(512 << 20)})

    def _policy(self, ports):
        return {'metadata': {'name': 'rel-preview-sandbox'}, 'spec': {
            'policyTypes': ['Ingress'],
            'podSelector': {'matchLabels': {'aidash-sandbox': 'true'}, 'matchExpressions': [
                {'key': 'aidash-v2', 'operator': 'DoesNotExist'}, {'key': 'aidash-journal', 'operator': 'DoesNotExist'}]},
            'ingress': [{'from': [{'namespaceSelector': {'matchLabels': {'kubernetes.io/metadata.name': 'app'}},
                                   'podSelector': {'matchLabels': {'app.kubernetes.io/instance': 'rel',
                                                                   'app.kubernetes.io/component': 'preview'}}}],
                         'ports': ports}]}}

    def test_the_handover_port_is_admitted_next_to_the_preview_port(self):
        found = preview_ingress_from_legacy([self._policy([{'protocol': 'TCP', 'port': 3000},
                                                           {'protocol': 'TCP', 'port': 6080}])])
        self.assertEqual((found['preview_port'], found['handover_port']), (3000, 6080))
        ingress = v2_preview_ingress(found)
        self.assertEqual([p['port'] for p in ingress[0]['ports']], [3000, 6080])
        only = preview_ingress_from_legacy([self._policy([{'protocol': 'TCP', 'port': 3000}])])
        self.assertNotIn('handover_port', only)
        self.assertEqual([p['port'] for p in v2_preview_ingress(only)[0]['ports']], [3000])

    def test_odd_handover_ports_are_refused(self):
        for second in ({'protocol': 'UDP', 'port': 6080}, {'port': 3000}, {'port': 0}, {'port': 6080, 'x': 1}):
            with self.subTest(second=second), self.assertRaises(ValueError):
                preview_ingress_from_legacy([self._policy([{'protocol': 'TCP', 'port': 3000}, second])])


class McpBridgeTest(unittest.TestCase):
    @staticmethod
    def _load_mcp_bridge():
        import importlib.util
        spec = importlib.util.spec_from_file_location(
            'mcp_bridge', Path(__file__).resolve().with_name('browser') / 'mcp_bridge.py')
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        return module

    def test_static_helper_cli_and_rejection_without_capability(self):
        from unittest.mock import patch
        mcp_bridge = self._load_mcp_bridge()
        with tempfile.TemporaryDirectory() as directory:
            binary = Path(directory) / 'aidash-pod-helper'
            manifest = Path(directory) / 'manifest.json'
            binary.write_text("""#!/usr/bin/env python3
import json, sys
assert sys.argv[1:3] == ['mcp', 'call']
request = json.loads(sys.stdin.buffer.readline())
print(json.dumps({'message': {'result': {'content': [
    {'type': 'text', 'text': request['params']['name']}]}}}))
""")
            binary.chmod(0o700)
            with patch.object(mcp_bridge, 'BINARY', str(binary)), patch.object(mcp_bridge, 'MANIFEST', str(manifest)):
                manifest.write_text('{"protocol_version":"2.1.0","capabilities":["mcp_session"]}')
                self.assertEqual(mcp_bridge.command(), [str(binary), 'mcp'])
                reply = mcp_bridge.load_mcp_session().call(
                    's', {'jsonrpc': '2.0', 'id': 1, 'method': 'tools/call',
                          'params': {'name': 'browser_snapshot', 'arguments': {}}}, 10)
                self.assertEqual(reply['result']['content'], [{'type': 'text', 'text': 'browser_snapshot'}])
                manifest.write_text('{"protocol_version":"2.1.0","capabilities":[]}')
                with self.assertRaisesRegex(ValueError, 'capability'):
                    mcp_bridge.load_mcp_session()

    def test_legacy_missing_mount_uses_packaged_bridge_for_serve_and_call(self):
        import os
        import sys
        import time
        from unittest.mock import patch
        mcp_bridge = self._load_mcp_bridge()

        with tempfile.TemporaryDirectory() as directory, patch.dict(os.environ, AIDASH_MCP_SESSION_MODULE='/missing'):
            argv = mcp_bridge.command()
            self.assertEqual(argv[0], '/.aidash-helpers/loader')
            self.assertEqual(Path(argv[-1]), Path(__file__).resolve().with_name('mcp_session.py'))
            path = os.path.join(directory, 's')
            server = """import sys,json
for line in sys.stdin:
    message = json.loads(line)
    if 'id' in message:
        print(json.dumps(dict(jsonrpc='2.0', id=message['id'], result=message['method'])), flush=True)
"""
            config = dict(command=[sys.executable, '-c', server], install='', env={}, plugin_data='.')
            process = subprocess.Popen([sys.executable, '-I', argv[-1], 'serve', path, json.dumps(config)], cwd=directory)
            try:
                module = mcp_bridge.load_mcp_session()
                deadline = time.monotonic() + 5
                while time.monotonic() < deadline and process.poll() is None:
                    try:
                        if os.path.exists(path) and module.ping(path):
                            break
                    except (FileNotFoundError, ConnectionRefusedError):
                        pass
                    time.sleep(.02)
                response = module.call(path, dict(jsonrpc='2.0', id=2, method='tools/list'), 5)
                self.assertEqual(response['result'], 'tools/list')
            finally:
                process.terminate()
                process.wait(timeout=10)


if __name__ == '__main__':
    unittest.main()
