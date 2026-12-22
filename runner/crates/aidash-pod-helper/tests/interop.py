"""Exercise the real CLI and its Python consumers in an isolated directory."""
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

import mcp_session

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
    # Only this case needs the consumers that choose the bridge.
    import helper_protocol
    import mcp_bridge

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
        # The control client reaches the same bridge through the static binary.
        static = mcp_bridge.load_mcp_session()
        assert static is mcp_bridge.StaticSession and static.ping(path)
        assert static.call(path, dict(jsonrpc='2.0', method='notifications/initialized'), 3) == {}
        answer = static.call(path, dict(jsonrpc='2.0', id=8, method='tools/call',
                                        params=dict(name='ブラウザ', arguments={})), 3)
        assert answer['result'] == {'content': [{'type': 'text', 'text': 'ブラウザ'}]}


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
