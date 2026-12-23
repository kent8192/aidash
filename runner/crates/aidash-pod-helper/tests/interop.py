"""Exercise the built helper binary from outside, as the Runner and a guest do."""
import contextlib
import http.client
import json
import os
from pathlib import Path
import signal
import socket
import subprocess
import sys
import tempfile
import time

binary, case = sys.argv[1:]
# An MCP server on stdio. Each request selects its behavior by method. Before
# an answer it sends the client a ping with the pending call's own ID, a
# notification and an unsupported request, and returns what it got back. It
# outlives the end of its input, so only the bridge's stop ends it.
SERVER = """
import json, os, pathlib, signal, sys, time
assert os.environ['PLUGIN_DATA'] == os.getcwd()
assert os.environ.get('HTTPS_PROXY') != 'untrusted'
signal.signal(signal.SIGHUP, signal.SIG_IGN)
pathlib.Path('server.pid').write_text(str(os.getpid()))
def send(**message):
    print(json.dumps(dict(jsonrpc='2.0', **message)), flush=True)
for line in sys.stdin:
    msg = json.loads(line)
    if 'id' not in msg:
        pathlib.Path('notified').write_text(msg['method'])
        continue
    if msg['method'] == 'slow':
        time.sleep(20)
    if msg['method'] == 'exit':
        sys.exit()
    send(id=msg['id'], method='ping')
    pong = json.loads(sys.stdin.readline())
    send(method='notifications/message', params={})
    send(id='s1', method='sampling/createMessage', params={})
    refused = json.loads(sys.stdin.readline())
    send(id=msg['id'], result=dict(params=msg.get('params'), pong=pong, refused=refused))
time.sleep(60)
"""


def invoke(*args, data=None):
    return subprocess.run([binary, *args], input=data, capture_output=True, timeout=6, check=True).stdout


def call(path, message, seconds=3):
    message = dict(message, jsonrpc='2.0')
    return json.loads(invoke('mcp', 'call', path, str(seconds), data=json.dumps(message).encode() + b'\n'))


def ready(path):
    ping = subprocess.run([binary, 'mcp', 'ping', path], capture_output=True, timeout=6)
    return ping.returncode == 0 and json.loads(ping.stdout) == {'ready': True}


def running(pid):
    try:
        os.kill(pid, 0)
    except ProcessLookupError:
        return False
    return True


def wait(predicate):
    end = time.monotonic() + 5
    while not predicate():
        assert time.monotonic() < end
        time.sleep(.02)


@contextlib.contextmanager
def serve():
    path = 'mcp.sock'
    Path('server.pid').unlink(missing_ok=True)
    config = dict(install='', plugin_data='.', env=dict(HTTPS_PROXY='untrusted'),
                  command=[sys.executable, '-u', '-c', SERVER])
    with subprocess.Popen([binary, 'mcp', 'serve', path, json.dumps(config)]) as child:
        try:
            wait(lambda: ready(path))
            wait(lambda: Path('server.pid').exists() and Path('server.pid').read_text())
            assert os.stat(path).st_mode & 0o777 == 0o600
            yield path, child
        finally:
            if child.poll() is None:
                child.send_signal(signal.SIGTERM)
            assert child.wait(timeout=7) == 0
            # The session ends with its server and its socket.
            assert not Path(path).exists()
            wait(lambda: not running(int(Path('server.pid').read_text())))


def bridge():
    manifest = invoke('manifest')
    assert manifest == invoke('--capabilities')
    manifest = json.loads(manifest)
    assert manifest['protocol_version'].split('.')[0] == '2'
    assert {'mcp_session', 'network_canary', 'supervise', 'stop', 'files'} <= set(manifest['capabilities'])
    with serve() as (path, child):
        assert call(path, dict(id=1, method='initialize'))['message']['id'] == 1
        assert call(path, dict(method='notifications/initialized')) == {'message': {}}
        # The session stays usable after it answered the server's own requests.
        for id in (2, 3):
            params = {'name': 'ブラウザ'}
            assert call(path, dict(id=id, method='tools/call', params=params)) == {'message': {
                'jsonrpc': '2.0', 'id': id, 'result': {
                    'params': params,
                    'pong': {'jsonrpc': '2.0', 'id': id, 'result': {}},
                    'refused': {'jsonrpc': '2.0', 'id': 's1',
                                'error': {'code': -32601, 'message': 'Method not found'}}}}}
        assert Path('notified').read_text() == 'notifications/initialized'
        assert child.poll() is None


def disconnect():
    # An uncertain call ends the session instead of reusing its stream.
    for method, reason in (('exit', b'exited'), ('slow', b'timed out')):
        with serve() as (path, child):
            try:
                call(path, dict(id=1, method=method), seconds=1)
            except subprocess.CalledProcessError as e:
                assert reason in e.stderr, e.stderr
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
