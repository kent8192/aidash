"""Runner request lines, logfmt quoting, traceparent parsing and stale_generation detail (#1428)."""
import http.client
import io
import json
import logging
import ssl
import threading
import time
import unittest
from http.server import ThreadingHTTPServer
from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace
from unittest.mock import Mock
from uuid import uuid4

import runner_log
from handler_fixture import Handler
from execution_pod import ExecutionPodError, stale_generation
from runner_log import logfmt_value, parse_traceparent
from task_pods import TaskPods

TRACE = 'ab' * 16
SPAN = 'cd' * 8


def fence(**extra):
    return dict(pod_id=str(uuid4()), pod_generation=3, task_id=str(uuid4()), task_generation=2,
                layer_id=str(uuid4()), scratch_space_id=str(uuid4()), base_manifest='0' * 64,
                manifest_bytes=2, **extra)


class LogfmtTest(unittest.TestCase):
    def test_plain_values_stay_bare(self):
        self.assertEqual(logfmt_value('/v3/health'), '/v3/health')
        self.assertEqual(logfmt_value(12), '12')

    def test_values_with_space_quote_or_equals_are_quoted_and_escaped(self):
        self.assertEqual(logfmt_value('a b'), '"a b"')
        self.assertEqual(logfmt_value('a=b'), '"a=b"')
        self.assertEqual(logfmt_value('say "hi"'), '"say \\"hi\\""')
        self.assertEqual(logfmt_value('a\\b'), '"a\\\\b"')
        self.assertEqual(logfmt_value(''), '""')

    def test_newlines_are_replaced_and_values_capped(self):
        self.assertEqual(logfmt_value('a\nb'), '"a b"')
        self.assertEqual(len(logfmt_value('x' * 1000)), 256)

    def test_unknown_keys_are_omitted(self):
        self.assertEqual(runner_log.logfmt(a=1, b=None, c='x y'), 'a=1 c="x y"')


class TraceparentTest(unittest.TestCase):
    def test_valid_header_yields_trace_id(self):
        self.assertEqual(parse_traceparent(f'00-{TRACE}-{SPAN}-01'), TRACE)

    def test_malformed_headers_are_ignored(self):
        for value in (None, '', 'garbage', f'00-{TRACE}-{SPAN}', f'00-{TRACE[:-1]}-{SPAN}-01',
                      f'00-{"0" * 32}-{SPAN}-01', f'00-{TRACE}-{"0" * 16}-01', f'00-{TRACE}-{SPAN}-0g',
                      f'00-{"Z" * 32}-{SPAN}-01', 7):
            self.assertIsNone(parse_traceparent(value), value)


class ConfigureTest(unittest.TestCase):
    def test_other_lines_carry_the_request_trace_id_and_level_follows_env(self):
        import os
        from unittest.mock import patch
        root = logging.getLogger(runner_log.ROOT)
        handlers, level = list(root.handlers), root.level
        self.addCleanup(lambda: (root.handlers.__setitem__(slice(None), handlers), root.setLevel(level)))
        root.handlers.clear()
        stream = io.StringIO()
        with patch.dict(os.environ, {'AIDASH_RUNNER_LOG_LEVEL': 'warning'}):
            runner_log.configure(stream)
        self.assertEqual(root.level, logging.WARNING)
        token = runner_log.set_trace_id(TRACE)
        try:
            runner_log.get_logger('x').warning('something broke')
            runner_log.get_logger('x').info('quiet')
        finally:
            runner_log.reset_trace_id(token)
        self.assertIn(f'something broke trace_id={TRACE}', stream.getvalue())
        self.assertNotIn('quiet', stream.getvalue())


class LevelTest(unittest.TestCase):
    def test_levels(self):
        level = runner_log.request_level
        self.assertEqual(level('POST', '/v3/tasks/x/layer/quiesce', 409), logging.INFO)
        self.assertEqual(level('GET', '/v3/health', 503), logging.INFO)
        self.assertEqual(level('POST', '/v3/tasks/x/commands/submit', 200, '/v2/commands/submit'), logging.INFO)
        self.assertEqual(level('GET', '/v2/allocations', 200), logging.DEBUG)
        self.assertEqual(level('POST', '/v3/task-pods/leases/confirm', 200), logging.DEBUG)
        self.assertEqual(level('POST', '/v3/tasks/x/files/read', 200, '/v2/files/read'), logging.DEBUG)

    def test_request_line_format(self):
        context = runner_log.request_context('/v3/tasks/' + 'a' * 8 + '-' + 'b' * 4 + '-' + 'c' * 4 + '-' + 'd' * 4 + '-' + 'e' * 12 + '/layer/quiesce',
                                             {'placement': {'task_id': 'T', 'pod_id': 'P', 'pod_generation': 3,
                                                            'task_generation': 2}})
        self.assertEqual(
            runner_log.request_line('POST', '/v3/tasks/x/layer/quiesce', 409, 12, context, 'stale_generation', TRACE),
            'runner_request method=POST path=/v3/tasks/x/layer/quiesce status=409 ms=12 task=T pod=P '
            f'pod_generation=3 task_generation=2 code=stale_generation trace_id={TRACE}')
        self.assertEqual(runner_log.request_line('GET', '/v3/health', 200, 1),
                         'runner_request method=GET path=/v3/health status=200 ms=1')

    def test_context_falls_back_to_url_task(self):
        task = str(uuid4())
        self.assertEqual(runner_log.request_context(f'/v3/tasks/{task}/x', {'a': 1}), {'task': task})


class DetailTest(unittest.TestCase):
    def pods(self, root):
        runner = SimpleNamespace(root=Path(root), execution_pods=SimpleNamespace(config={}))
        return TaskPods(runner)

    def test_lease_expired_detail(self):
        with TemporaryDirectory() as root:
            with self.assertRaises(ExecutionPodError) as failure:
                self.pods(root).confirm(('pod', 4), int(time.time()) - 5)
        self.assertEqual(failure.exception.code, 'stale_generation')
        self.assertEqual(failure.exception.detail['reason'], 'lease_expired')
        self.assertEqual(failure.exception.detail['requested_pod_generation'], 4)

    def test_placement_changed_detail_carries_compared_generations(self):
        with TemporaryDirectory() as root:
            pods = self.pods(root)
            old = fence()
            old.update(pod_id=str(uuid4()))
            new = dict(old, pod_generation=2, task_generation=2)  # not a successor of generation 3
            marker = Path(root) / 'task-pods' / old['pod_id'] / 'placement.json'
            marker.parent.mkdir(parents=True)
            marker.write_text(json.dumps(old))
            with self.assertRaises(ExecutionPodError) as failure:
                pods.request(old['task_id'], '/v2/commands/submit', {'placement': new, 'lease_expires_at': 0}, Mock())
        detail = failure.exception.detail
        self.assertEqual(detail['reason'], 'placement_not_successor')
        self.assertEqual((detail['requested_pod_generation'], detail['current_pod_generation']), (2, 3))
        self.assertEqual((detail['requested_task_generation'], detail['current_task_generation']), (2, 2))

    def test_retired_detail(self):
        with TemporaryDirectory() as root:
            pods = self.pods(root)
            binding = fence()
            folder = Path(root) / 'task-pods' / binding['pod_id']
            folder.mkdir(parents=True)
            (folder / 'retired.json').write_text('3')
            with self.assertRaises(ExecutionPodError) as failure:
                pods.request(binding['task_id'], '/v2/commands/submit', {'placement': binding}, Mock())
        self.assertEqual(failure.exception.detail['reason'], 'placement_retired')
        self.assertEqual(failure.exception.detail['retired_pod_generation'], 3)

    def test_helper_logs_reason_and_values(self):
        with self.assertLogs('aidash.runner', 'INFO') as logs:
            error = stale_generation('pod_ended', 'Pod ended', pod_id='p', phase=None)
        self.assertEqual(error.detail, {'reason': 'pod_ended', 'pod_id': 'p'})
        self.assertIn('stale_generation refused reason=pod_ended pod_id=p message="Pod ended"', logs.output[0])


class ResponseDisconnectTest(unittest.TestCase):
    def test_reset_waiting_for_next_request_does_not_blame_the_completed_request(self):
        sock = Mock()
        sock.makefile.return_value.readline.side_effect = [
            b'GET /v1/activity HTTP/1.1\r\n', b'Authorization: Bearer t\r\n', b'\r\n', ConnectionResetError()]
        server = SimpleNamespace(runner=SimpleNamespace(token='t', activity=lambda: {'busy': False}))
        with self.assertLogs('aidash.runner.control', 'WARNING') as logs:
            handler = Handler(sock, ('127.0.0.1', 1234), server)
        self.assertTrue(handler.close_connection)
        self.assertIn(b'200 OK', sock.sendall.call_args_list[0].args[0])
        self.assertEqual(len(logs.records), 1)
        self.assertIn('error=ConnectionResetError', logs.output[0])
        self.assertNotIn('/v1/activity', logs.output[0])
        self.assertNotIn('status=', logs.output[0])

    def test_disconnect_stops_writes_and_closes_keep_alive_without_a_traceback(self):
        task = f'/v3/tasks/{uuid4()}/pods/ensure'
        blob = f'/v3/spaces/{uuid4()}/base/blobs/{"a" * 64}'
        pods = Mock()
        pods.request.return_value = {'ok': True}
        server = SimpleNamespace(runner=SimpleNamespace(token='t', task_pods=pods))
        for method, path, status, write, error in (
            ('POST', task, 200, 1, BrokenPipeError),
            ('POST', task, 200, 2, ssl.SSLEOFError),
            ('OPTIONS', blob, 204, 1, ConnectionResetError),
            ('HEAD', blob, 412, 1, ssl.SSLZeroReturnError),
            ('PATCH', blob, 412, 2, BrokenPipeError),
            ('POST', task, 100, 1, ConnectionAbortedError),
            ('PUT', task, 501, 2, ConnectionResetError),
        ):
            with self.subTest(method=method, status=status, write=write, error=error):
                expect = 'Expect: 100-continue\r\n' if status == 100 else ''
                # A queued second request exposes accidental keep-alive after a failed write.
                request = (f'{method} {path}?secret=hidden HTTP/1.1\r\nAuthorization: Bearer t\r\n'
                           f'{expect}Content-Length: 2\r\n\r\n{{}}GET /v3/health HTTP/1.1\r\n\r\n')
                sock = Mock()
                sock.makefile.return_value = io.BytesIO(request.encode())
                sock.sendall.side_effect = [None] * (write - 1) + [
                    error('private detail'), AssertionError('wrote again after disconnect')]
                with self.assertLogs('aidash.runner.control', 'WARNING') as logs:
                    handler = Handler(sock, ('127.0.0.1', 1234), server)
                self.assertTrue(handler.close_connection)
                self.assertEqual(sock.sendall.call_count, write)
                self.assertEqual(len(logs.records), 1)
                self.assertEqual(logs.records[0].levelno, logging.WARNING)
                for field in ('runner_client_disconnected', f'method={method}', f'path={path}',
                              f'status={status}', f'error={error.__name__}'):
                    self.assertIn(field, logs.output[0])
                for text in ('Traceback', 'secret', 'private detail'):
                    self.assertNotIn(text, logs.output[0])


class HandlerTest(unittest.TestCase):
    """Drive the real Handler over HTTP with a stub Runner."""

    def setUp(self):
        self.calls = []
        task_pods = SimpleNamespace(request=self.request, last_renewals={'pods': []})
        self.server = ThreadingHTTPServer(('127.0.0.1', 0), Handler)
        self.server.runner = SimpleNamespace(token='t', task_pods=task_pods)
        threading.Thread(target=self.server.serve_forever, daemon=True).start()
        self.addCleanup(self.server.server_close)
        self.addCleanup(self.server.shutdown)
        self.outcome = None
        self.task = str(uuid4())

    def request(self, task, path, body, dispatch):
        if isinstance(self.outcome, Exception):
            raise self.outcome
        return self.outcome

    def call(self, method, path, body=None, headers=None):
        connection = http.client.HTTPConnection('127.0.0.1', self.server.server_port)
        connection.request(method, path, json.dumps(body) if body is not None else None,
                           dict({'Authorization': 'Bearer t'}, **(headers or {})))
        response = connection.getresponse()
        data = json.loads(response.read())
        connection.close()
        return response.status, data

    def test_refusal_is_logged_at_info_with_trace_and_detail_is_returned(self):
        detail = {'reason': 'placement_changed', 'requested_pod_generation': 3, 'current_pod_generation': 4}
        self.outcome = ExecutionPodError('stale_generation', 'Task Pod placement has changed', detail)
        body = {'placement': fence(), 'lease_expires_at': 1}
        with self.assertLogs('aidash.runner', 'DEBUG') as logs:
            status, data = self.call('POST', f'/v3/tasks/{self.task}/layer/quiesce', body,
                                     {'traceparent': f'00-{TRACE}-{SPAN}-01'})
        self.assertEqual(status, 409)
        self.assertEqual(data, {'code': 'stale_generation', 'message': 'Task Pod placement has changed',
                                'detail': detail})
        lines = [r for r in logs.records if r.getMessage().startswith('runner_request')]
        self.assertEqual(len(lines), 1)
        message = lines[0].getMessage()
        self.assertEqual(lines[0].levelno, logging.INFO)
        for part in (f'method=POST path=/v3/tasks/{self.task}/layer/quiesce status=409', 'ms=',
                     f'task={body["placement"]["task_id"]}', f'pod={body["placement"]["pod_id"]}',
                     'pod_generation=3 task_generation=2', 'code=stale_generation', f'trace_id={TRACE}'):
            self.assertIn(part, message)

    def test_error_without_detail_keeps_the_old_body(self):
        self.outcome = ExecutionPodError('queue_full', 'busy')
        body = {'placement': fence(), 'lease_expires_at': 1}
        status, data = self.call('POST', f'/v3/tasks/{self.task}/files/read', body)
        self.assertEqual((status, data), (503, {'code': 'queue_full', 'message': 'busy'}))

    def test_successful_get_is_debug_and_malformed_traceparent_does_not_fail(self):
        with self.assertLogs('aidash.runner', 'DEBUG') as logs:
            status, _ = self.call('GET', '/v3/task-pods/leases', None, {'traceparent': 'nonsense'})
        self.assertEqual(status, 200)
        line = [r for r in logs.records if r.getMessage().startswith('runner_request')][0]
        self.assertEqual(line.levelno, logging.DEBUG)
        self.assertNotIn('trace_id=', line.getMessage())

    def test_successful_mutating_call_is_info_and_trace_is_cleared_afterwards(self):
        self.outcome = {'ok': True}
        body = {'placement': fence(), 'lease_expires_at': 1}
        with self.assertLogs('aidash.runner', 'DEBUG') as logs:
            self.call('POST', f'/v3/tasks/{self.task}/commands/submit', body)
        line = [r for r in logs.records if r.getMessage().startswith('runner_request')][0]
        self.assertEqual((line.levelno, 'status=200' in line.getMessage()), (logging.INFO, True))
        self.assertIsNone(runner_log.current_trace_id())


if __name__ == '__main__':
    unittest.main()
