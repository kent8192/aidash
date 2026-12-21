import asyncio
import base64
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
