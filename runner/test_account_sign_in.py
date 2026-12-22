"""Exercise loopback OAuth delivery in the ACP image helper."""
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
import json
import os
import subprocess
import threading
from acp_test_binary import acp_binary
import pytest


def run_delivery(tmp_path, port, *, callback_host='127.0.0.1', path='/auth/callback'):
    state_dir = tmp_path / 'acp-sign-in'
    state_dir.mkdir(exist_ok=True)
    challenge_file = state_dir / 'challenge.json'
    challenge = {
        'flow': 'loopback_redirect',
        'harness': 'codex',
        'authorization_url': f'https://auth.openai.com/oauth/authorize?state=ok-state&redirect_uri=http%3A%2F%2F{callback_host}%3A{port}{path}',
        'callback_host': callback_host,
        'callback_port': port,
        'callback_path': path,
        'state': 'ok-state',
    }
    challenge_file.write_text(json.dumps(challenge), encoding='utf-8')
    callback_url = f'http://{callback_host}:{port}{path}?code=auth-code&state=ok-state'
    challenge_file.chmod(0o600)
    result = subprocess.run([acp_binary(), 'account-sign-in', '--deliver-callback'],
                            env={**os.environ, 'TMPDIR': str(tmp_path)},
                            input=json.dumps({'callback_url': callback_url}).encode(),
                            capture_output=True, check=True, timeout=15)
    assert json.loads(result.stdout) == {'delivered': True}
    assert result.stderr == b''


def start_loopback_server(handler_cls):
    server = ThreadingHTTPServer(('127.0.0.1', 0), handler_cls)
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    return server, thread


def test_codex_loopback_redirect_follows_to_success(tmp_path):
    seen = []

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):
            seen.append((self.path, self.headers.get('Host')))
            if self.path.startswith('/auth/callback?'):
                self.send_response(302)
                self.send_header('Location', f'http://127.0.0.1:{self.server.server_port}/success?ok=1')
                self.end_headers()
                self.wfile.write(b'redirecting secret body')
                return
            assert self.path == '/success?ok=1'
            self.send_response(200)
            self.end_headers()
            self.wfile.write(b'ok secret body')

        def log_message(self, format, *args):
            pass

    server, thread = start_loopback_server(Handler)
    try:
        run_delivery(tmp_path, server.server_port)
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=2)

    assert [path for path, _ in seen] == [
        '/auth/callback?code=auth-code&state=ok-state',
        '/success?ok=1',
    ]
    assert all(host == f'127.0.0.1:{server.server_port}' for _, host in seen)


def test_relative_loopback_redirect_is_followed(tmp_path):
    seen = []

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):
            seen.append(self.path)
            if self.path.startswith('/auth/callback?'):
                self.send_response(302)
                self.send_header('Location', '/success')
                self.end_headers()
                return
            self.send_response(200)
            self.end_headers()

        def log_message(self, format, *args):
            pass

    server, thread = start_loopback_server(Handler)
    try:
        run_delivery(tmp_path, server.server_port)
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=2)

    assert seen == ['/auth/callback?code=auth-code&state=ok-state', '/success']


@pytest.mark.parametrize(
    'location_fn',
    [
        lambda port: 'https://example.com/done',
        lambda port: f'http://127.0.0.1:{port + 1}/success',
        lambda port: '//example.com/x',
        lambda port: f'http://user@127.0.0.1:{port}/success',
    ],
)
def test_non_loopback_or_disallowed_redirects_are_not_followed(tmp_path, location_fn):
    seen = []

    class Handler(BaseHTTPRequestHandler):
        def do_GET(self):
            seen.append(self.path)
            self.send_response(302)
            self.send_header('Location', location_fn(self.server.server_port))
            self.end_headers()

        def log_message(self, format, *args):
            pass

    server, thread = start_loopback_server(Handler)
    try:
        run_delivery(tmp_path, server.server_port)
    finally:
        server.shutdown()
        server.server_close()
        thread.join(timeout=2)

    assert seen == ['/auth/callback?code=auth-code&state=ok-state']
