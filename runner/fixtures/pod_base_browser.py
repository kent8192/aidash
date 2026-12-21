"""Run inside the guest sandbox with a prepared read-only helper mount."""
import base64
import json
import os
from pathlib import Path
import secrets
import socket
import subprocess
import sys
import time

browser = Path('/opt/aidash/browser')
token = secrets.token_urlsafe(32)


def ctl(action, *args, request=None):
    return json.loads(subprocess.check_output(
        [sys.executable, '-I', browser / 'ctl.py', action, 'a4', *args],
        input=json.dumps(request).encode(), timeout=35))


ctl('prepare', request=dict(token=token, handover_port=6080))
with subprocess.Popen([sys.executable, '-I', browser / 'session.py', 'a4']) as child:
    try:
        deadline = time.monotonic() + 90
        while time.monotonic() < deadline and child.poll() is None:
            if ctl('status')['state'] == 'ready':
                break
            time.sleep(.25)
        assert ctl('status')['state'] == 'ready', ctl('status')
        result = ctl('call', '25', request=dict(tool='browser_snapshot'))
        assert not result['is_error'] and 'about:blank' in str(result), result
        print('Playwright MCP browser_snapshot passed')
        with socket.create_connection(('127.0.0.1', 6080), timeout=5) as sock:
            key = base64.b64encode(os.urandom(16)).decode()
            sock.sendall((f'GET /websockify?token={token} HTTP/1.1\r\nHost: localhost:6080\r\n'
                          'Connection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Version: 13\r\n'
                          f'Sec-WebSocket-Key: {key}\r\n\r\n').encode())
            data = b''
            while len(data) < 4096 and b'RFB ' not in data:
                chunk = sock.recv(4096)
                if not chunk:
                    break
                data += chunk
            assert b' 101 ' in data and b'RFB ' in data
            print('handover WebSocket and VNC greeting passed')
    finally:
        child.terminate()
        child.wait(timeout=15)
assert not Path('/tmp/aidash-browser/tokens/a4.tok').exists()
