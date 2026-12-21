"""Run inside the sandbox image with writable tmpfs at /references, /work and /run/aidash.

Mount the pod helper directory read-only at /.aidash-helpers for the browser test.
Use a fresh container with network disabled and a 512 MiB /dev/shm.
"""
import json
import os
from pathlib import Path
import secrets
import socket
import subprocess
import time
import unittest

from docx import Document
from pypdf import PdfWriter

TOOLS = '/opt/aidash/aidash-sandbox-tools'
SOURCE = Path('/references/original')


def invoke(*args, data=None):
    return json.loads(subprocess.check_output(
        [TOOLS, *args], input=json.dumps(data).encode(), timeout=60))


class Sandbox(unittest.TestCase):
    def test_render(self):
        pdf = PdfWriter()
        pdf.add_blank_page(width=200, height=200)
        pdf.add_blank_page(width=7200, height=7200)
        pdf.write(SOURCE)
        for page in ('0', '3'):
            self.assertEqual(invoke('render', page), {'state': 'page_out_of_range', 'page_count': 2})
        for page, dpi in [('1', 150), ('2', 40)]:
            result = invoke('render', page)
            self.assertEqual(result['state'], 'ready')
            self.assertEqual(result['dpi'], dpi)
            png = Path('/work/page.png').read_bytes()
            self.assertTrue(png.startswith(b'\x89PNG'))
            self.assertLessEqual(int.from_bytes(png[16:20], 'big'), 4096)
            self.assertEqual(result['bytes'], len(png))

        document = Document()
        document.add_paragraph('Office export')
        document.save(SOURCE)
        self.assertEqual(invoke('render', '1', 'eyJ0ZXh0X29ubHkiOnRydWV9'),
                         {'state': 'text', 'text': 'Office export', 'page_count': 1, 'truncated': False})

    def test_browser(self):
        def ctl(action, *args, data=None):
            return invoke('browser', 'ctl', action, 'test', *args, data=data)

        token = secrets.token_urlsafe(32)
        ctl('prepare', data={'token': token, 'handover_port': 6080, 'storage_state': {'cookies': []}})
        with subprocess.Popen([TOOLS, 'browser', 'session', 'test'],
                              env={**os.environ, 'HOME': '/root',
                                   'HTTPS_PROXY': 'http://aidash:dummy@127.0.0.1:1'}) as session:
            try:
                deadline = time.monotonic() + 90
                while ctl('status')['state'] != 'ready':
                    self.assertIsNone(session.poll())
                    self.assertLess(time.monotonic(), deadline)
                    time.sleep(.25)
                result = ctl('call', '20', data={'tool': 'browser_snapshot', 'arguments': {}})
                self.assertFalse(result['is_error'])
                self.assertTrue(result['content'])
                self.assertIn('cookies', ctl('state')['storage_state'])
                with socket.create_connection(('127.0.0.1', 6080), 5) as client:
                    client.sendall((
                        f'GET /websockify?token={token} HTTP/1.1\r\nHost: localhost\r\n'
                        'Connection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\n'
                        'Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n').encode())
                    reply = bytearray()
                    while b'RFB' not in reply:
                        chunk = client.recv(4096)
                        self.assertTrue(chunk)
                        reply.extend(chunk)
                    self.assertTrue(reply.startswith(b'HTTP/1.1 101'))
            finally:
                session.terminate()
                try:
                    self.assertEqual(session.wait(10), 0)
                except subprocess.TimeoutExpired:
                    session.kill()
                    raise
        self.assertEqual(ctl('status'), {'state': 'absent'})
        self.assertFalse(Path('/tmp/aidash-browser/tokens/test.tok').exists())


if __name__ == '__main__':
    unittest.main()
