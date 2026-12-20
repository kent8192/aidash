"""Contracts for the Agent Browser: proxy credential injection, handover tokens, the tab cap,
the Runner's browser endpoints and the Pod's shared-memory and handover-port wiring."""
import asyncio
import base64
import json
import os
import stat
import sys
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace

sys.path.insert(0, str(Path(__file__).resolve().parent / 'browser'))

import proxy  # noqa: E402
import tabs  # noqa: E402
import tokens  # noqa: E402
import ctl  # noqa: E402
import session  # noqa: E402

from execution_pod import (ExecutionPodController, ExecutionPodError,  # noqa: E402
                           preview_ingress_from_legacy, v2_preview_ingress)

from task_pod_fixtures import execution_manifests  # noqa: E402

AUTH = proxy.basic_credential('secret-cred')
RUN = 'a1b2c3d4-0000-4000-8000-000000000001'
OPERATION = '11111111-1111-4111-8111-111111111111'


class ProxyHeaderTest(unittest.TestCase):
    def test_connect_gets_the_gateway_credential_and_keeps_the_target(self):
        head = b'CONNECT example.com:443 HTTP/1.1\r\nHost: example.com:443\r\nUser-Agent: x\r\n\r\n'
        out = proxy.rewrite_head(head, AUTH)
        self.assertTrue(out.startswith(b'CONNECT example.com:443 HTTP/1.1\r\n'))
        self.assertIn(b'Proxy-Authorization: Basic ' + base64.b64encode(b'aidash:secret-cred') + b'\r\n', out)
        self.assertNotIn(b'Connection: close', out)
        self.assertTrue(out.endswith(b'\r\n\r\n'))

    def test_a_client_supplied_credential_is_replaced(self):
        head = (b'GET http://example.com/ HTTP/1.1\r\nproxy-authorization: Basic Zm9vOmJhcg==\r\n'
                b'Proxy-Connection: keep-alive\r\nConnection: keep-alive\r\n\r\n')
        out = proxy.rewrite_head(head, AUTH)
        self.assertEqual(out.lower().count(b'proxy-authorization'), 1)
        self.assertNotIn(b'Zm9vOmJhcg', out)
        self.assertNotIn(b'keep-alive', out)
        # A plain request must not let a later request reuse the connection without the credential.
        self.assertIn(b'Connection: close\r\n', out)

    def test_malformed_heads_are_refused(self):
        for head in (b'GET / HTTP/1.1\r\n', b'BAD\r\n\r\n'):
            with self.subTest(head=head), self.assertRaises(ValueError):
                proxy.rewrite_head(head, AUTH)

    def test_the_relay_adds_the_credential_before_the_gateway_sees_the_request(self):
        async def scenario():
            seen = []

            async def gateway(reader, writer):
                seen.append(await reader.readuntil(b'\r\n\r\n'))
                writer.write(b'HTTP/1.1 200 Connection Established\r\n\r\npong')
                await writer.drain()
                writer.close()

            upstream = await asyncio.start_server(gateway, '127.0.0.1', 0)
            port = upstream.sockets[0].getsockname()[1]
            local = await proxy.start(('127.0.0.1', port), 'secret-cred')
            local_port = local.sockets[0].getsockname()[1]
            reader, writer = await asyncio.open_connection('127.0.0.1', local_port)
            writer.write(b'CONNECT example.com:443 HTTP/1.1\r\nHost: example.com:443\r\n\r\n')
            await writer.drain()
            reply = await asyncio.wait_for(reader.read(), 5)
            writer.close()
            local.close()
            upstream.close()
            return seen, reply

        seen, reply = asyncio.run(scenario())
        self.assertIn(b'Proxy-Authorization: Basic ' + base64.b64encode(b'aidash:secret-cred'), seen[0])
        self.assertTrue(reply.endswith(b'pong'))

    def test_an_unreachable_gateway_answers_502(self):
        async def scenario():
            local = await proxy.start(('127.0.0.1', 1), 'secret-cred')
            reader, writer = await asyncio.open_connection('127.0.0.1', local.sockets[0].getsockname()[1])
            writer.write(b'CONNECT example.com:443 HTTP/1.1\r\n\r\n')
            reply = await asyncio.wait_for(reader.read(), 5)
            writer.close()
            local.close()
            return reply

        self.assertTrue(asyncio.run(scenario()).startswith(b'HTTP/1.1 502'))


class TokenFileTest(unittest.TestCase):
    def test_token_maps_to_the_runs_vnc_port_and_is_private(self):
        with tempfile.TemporaryDirectory() as root:
            token = tokens.new_token()
            path = tokens.write_token(RUN, token, 5901, token_dir=root + '/tokens')
            self.assertEqual(Path(path).read_text(), token + ': 127.0.0.1:5901\n')
            self.assertEqual(stat.S_IMODE(os.stat(path).st_mode), 0o600)
            self.assertEqual(stat.S_IMODE(os.stat(root + '/tokens').st_mode), 0o700)
            tokens.write_token(RUN, token, 5902, token_dir=root + '/tokens')  # replaced, not appended
            self.assertEqual(Path(path).read_text(), token + ': 127.0.0.1:5902\n')

    def test_removal_revokes_and_is_idempotent(self):
        with tempfile.TemporaryDirectory() as root:
            path = tokens.write_token(RUN, tokens.new_token(), 5901, token_dir=root)
            tokens.remove_token(RUN, token_dir=root)
            tokens.remove_token(RUN, token_dir=root)
            self.assertFalse(os.path.exists(path))

    def test_tokens_are_long_random_and_validated(self):
        self.assertNotEqual(tokens.new_token(), tokens.new_token())
        self.assertRegex(tokens.new_token(), tokens.TOKEN_PATTERN)
        with tempfile.TemporaryDirectory() as root:
            for token, port in (('short', 5900), ('x' * 40 + ' ', 5900), (tokens.new_token(), 80)):
                with self.subTest(token=token[:6], port=port), self.assertRaises(ValueError):
                    tokens.write_token(RUN, token, port, token_dir=root)

    def test_run_ids_cannot_escape_the_token_directory(self):
        for run in ('../x', 'a/b', '', 'a' * 65, None):
            with self.subTest(run=run), self.assertRaises(ValueError):
                tokens.token_path(run)


class TabCapTest(unittest.TestCase):
    def test_under_the_cap_nothing_closes(self):
        self.assertEqual(tabs.cap_tabs([], ['a', 'b']), (['a', 'b'], []))

    def test_the_newest_tabs_above_the_cap_close_and_the_oldest_stay(self):
        known = ['a', 'b', 'c', 'd', 'e']
        order, close = tabs.cap_tabs(known, ['e', 'c', 'a', 'b', 'd', 'f', 'g'])
        self.assertEqual(close, ['f', 'g'])
        self.assertEqual(order, known)

    def test_closed_tabs_leave_the_order_and_new_ones_append(self):
        self.assertEqual(tabs.cap_tabs(['a', 'b', 'c'], ['c', 'a', 'z']), (['a', 'c', 'z'], []))

    def test_notice_names_the_limit(self):
        self.assertIn('at most 5 tabs per Run', tabs.notice(1))
        self.assertIn('Closed 2 newest tabs', tabs.notice(2))

    def test_close_page_rejects_odd_ids(self):
        with self.assertRaises(ValueError):
            tabs.close_page(9300, '../json/version')


class SessionHelperTest(unittest.TestCase):
    def test_gateway_and_credential_come_from_the_run_proxy_variable(self):
        self.assertEqual(session.gateway_from_environment({'HTTPS_PROXY': 'http://aidash:tok_1@10.0.0.5:3128'}),
                         (('10.0.0.5', 3128), 'tok_1'))
        with self.assertRaises(RuntimeError):
            session.gateway_from_environment({'HTTPS_PROXY': 'http://other:tok@10.0.0.5:3128'})
        with self.assertRaises(RuntimeError):
            session.gateway_from_environment({})

    def test_slots_are_distinct_and_reclaimed_when_their_process_is_gone(self):
        with tempfile.TemporaryDirectory() as root:
            first = session.allocate_slot(root)
            os.mkdir(os.path.join(root, 'slots', '1'))
            Path(root, 'slots', '1', 'pid').write_text('2147483000')  # no such process
            self.assertEqual((first, session.allocate_slot(root)), (0, 1))
            session.release_slot(0, root)
            self.assertEqual(session.allocate_slot(root), 0)

    def test_ports_follow_the_slot(self):
        self.assertEqual(session.ports(3), {'display': ':103', 'cdp': 9303, 'vnc': 5903})

    def test_request_validation(self):
        good = {'token': tokens.new_token(), 'handover_port': 6080, 'storage_state': {'cookies': [], 'origins': []}}
        self.assertIs(session.validate_request(good), good)
        for bad in ({**good, 'token': 'x'}, {**good, 'handover_port': 80}, {**good, 'storage_state': []}):
            with self.subTest(bad=list(bad)), self.assertRaises(ValueError):
                session.validate_request(bad)

    def test_a_lost_mcp_answer_is_not_reported_as_a_tool_error(self):
        # The bridge's RuntimeError (timeout, broken stream) must make ctl exit non-zero, so the
        # Runner reports the outcome unknown instead of an ordinary tool error.
        def lost(*_):
            raise RuntimeError('MCP call timed out; session closed')
        original = ctl.load_mcp_session
        ctl.load_mcp_session = lambda: SimpleNamespace(call=lost)
        try:
            with self.assertRaises(RuntimeError):
                ctl.call(RUN, 5, {'tool': 'browser_click', 'arguments': {}})
        finally:
            ctl.load_mcp_session = original

    def test_the_mcp_result_is_flattened_and_errors_are_flagged(self):
        self.assertEqual(ctl.tool_result({'result': {'content': [{'type': 'text', 'text': 'ok'}]}}),
                         {'content': [{'type': 'text', 'text': 'ok'}], 'is_error': False})
        self.assertTrue(ctl.tool_result({'result': {'content': [], 'isError': True}})['is_error'])
        self.assertTrue(ctl.tool_result({'error': {'message': 'boom'}})['is_error'])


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
    def test_static_helper_cli_and_rejection_without_capability(self):
        from unittest.mock import patch
        import mcp_bridge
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
                result = ctl.call(RUN, 10, {'tool': 'browser_snapshot'})
                self.assertEqual(result['content'], [{'type': 'text', 'text': 'browser_snapshot'}])
                manifest.write_text('{"protocol_version":"2.1.0","capabilities":[]}')
                with self.assertRaisesRegex(ValueError, 'capability'):
                    ctl.load_mcp_session()

    def test_legacy_missing_mount_uses_packaged_bridge_for_serve_and_call(self):
        import subprocess
        import time
        from unittest.mock import patch
        import mcp_bridge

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
                deadline = time.monotonic() + 5
                while not os.path.exists(path) and time.monotonic() < deadline and process.poll() is None:
                    time.sleep(.02)
                session.Browser.initialize_mcp(path)
                response = ctl.load_mcp_session().call(path, dict(jsonrpc='2.0', id=2, method='tools/list'), 5)
                self.assertEqual(response['result'], 'tools/list')
            finally:
                process.terminate()
                process.wait(timeout=10)


if __name__ == '__main__':
    unittest.main()
