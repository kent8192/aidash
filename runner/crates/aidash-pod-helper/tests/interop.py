"""Exercise the real CLI and both Python consumers in an isolated directory."""
import contextlib
import http.client
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import tempfile
import time

import ctl
import helper_protocol
import mcp_bridge
import mcp_session
import session

binary, case = sys.argv[1:]
mock = """
import json, os, sys, time
assert os.environ['PLUGIN_DATA'] == os.getcwd()
assert os.environ.get('HTTPS_PROXY') != 'untrusted'
for line in sys.stdin:
    msg = json.loads(line)
    if 'id' not in msg:
        continue
    if msg['method'] == 'slow':
        time.sleep(20)
    if msg['method'] == 'exit':
        break
    print(json.dumps(dict(id=msg['id'], method='ping')), flush=True)
    assert json.loads(sys.stdin.readline()) == dict(jsonrpc='2.0', id=msg['id'], result={})
    print(json.dumps(dict(id=msg['id'], result=dict(content=[
        dict(type='text', text=msg.get('params', {}).get('name', msg['method']))]))), flush=True)
"""


def invoke(*args, data=None):
    return subprocess.run([binary, *args], input=data, capture_output=True, timeout=6, check=True).stdout


def wait(predicate):
    end = time.monotonic() + 5
    while not predicate():
        assert time.monotonic() < end
        time.sleep(.02)


@contextlib.contextmanager
def serve():
    path = 'mcp.sock'
    config = dict(install='', plugin_data='.', env=dict(HTTPS_PROXY='untrusted'),
                  command=[sys.executable, '-u', '-c', mock])
    with subprocess.Popen([binary, 'mcp', 'serve', path, json.dumps(config)]) as child:
        try:
            def ready():
                try:
                    return mcp_session.ping(path)
                except (FileNotFoundError, ConnectionRefusedError):
                    return False

            wait(ready)
            assert os.stat(path).st_mode & 0o777 == 0o600
            assert json.loads(invoke('mcp', 'ping', path)) == {'ready': True}
            yield path, child
        finally:
            if child.poll() is None:
                child.terminate()
            assert child.wait(timeout=7) == 0
            assert not Path(path).exists()


def bridge():
    manifest = invoke('manifest')
    assert manifest == invoke('--capabilities')
    helper_protocol.validate_manifest(json.loads(manifest))
    Path('manifest.json').write_bytes(manifest)
    mcp_bridge.BINARY = binary
    mcp_bridge.MANIFEST = 'manifest.json'
    assert mcp_bridge.command() == [binary, 'mcp']
    with serve() as (path, _):
        response = mcp_session.call(path, dict(id=7, method='hello'), 3)
        assert response['result']['content'][0]['text'] == 'hello'
        session.Browser.initialize_mcp(path)
        # Map only the Pod's absolute socket name to the temporary directory.
        original = mcp_bridge.StaticSession.call

        def local(remote, message, timeout):
            assert remote == '/run/aidash/mcp-browser-run.sock'
            return original(path, message, timeout)

        mcp_bridge.StaticSession.call = staticmethod(local)
        ctl.tokens.ROOT = os.getcwd()
        assert ctl.call('run', 3, {'tool': 'ブラウザ'}) == {
            'is_error': False, 'content': [{'type': 'text', 'text': 'ブラウザ'}]}


def disconnect():
    for method in ('exit', 'slow'):
        with serve() as (path, child):
            try:
                invoke('mcp', 'call', path, '1', data=json.dumps(dict(id=1, method=method)).encode()+b'\n')
            except subprocess.CalledProcessError as e:
                assert (b'timed out' if method == 'slow' else b'exited') in e.stderr, e.stderr
            else:
                raise AssertionError('lost answer accepted')
            assert child.wait(timeout=6) == 0
    with serve() as (path, child):
        with socket.socket(socket.AF_UNIX) as client:
            client.connect(path)
        assert child.wait(timeout=6) == 0


def canary():
    host = '127.0.0.1'
    nonce = bytes(range(16))
    with socket.socket() as s, socket.socket(type=socket.SOCK_DGRAM) as u:
        s.bind((host, 0))
        u.bind((host, 0))
        tcp, udp = s.getsockname()[1], u.getsockname()[1]

    def connected():
        return json.loads(invoke('network-canary', 'connect', host, str(tcp)))['connected']

    def get(route):
        with contextlib.closing(http.client.HTTPConnection(host, tcp, timeout=2)) as conn:
            conn.request('GET', '/' + route)
            return conn.getresponse().read()

    assert not connected()
    with subprocess.Popen([binary, 'network-canary', 'serve', str(tcp), str(udp), nonce.hex()]) as child:
        try:
            wait(connected)
            assert get('ready') == b'ready' and get('seen') == b'false'
            invoke('network-canary', 'udp-control', host, str(udp), nonce.hex())
            wait(lambda: get('control-seen') == b'true')
            assert get('seen') == b'false'
            with socket.socket(type=socket.SOCK_DGRAM) as u:
                u.sendto(nonce, (host, udp))
            wait(lambda: get('seen') == b'true')
        finally:
            child.terminate()


with tempfile.TemporaryDirectory() as scratch:
    os.chdir(scratch)
    {'canary': canary, 'bridge': bridge, 'disconnect': disconnect}[case]()
