r"""Disposable Linux container test. $HELPER and $TOOLS are Linux builds of
aidash-pod-helper and aidash-sandbox-tools. Docker mounts a tmpfs noexec by
default, and the guest root on it holds the commands the test runs.

    docker run --rm --network none --security-opt no-new-privileges \
        --tmpfs /scratch-system:exec --tmpfs /scratch-system/scratch:exec,size=8m \
        -e AIDASH_POD_UID=pod -e AIDASH_PROCESS_LIMIT=128 \
        -v $HELPER:/helper:ro -v $TOOLS:/sandbox-tools:ro -v $PWD/pod.py:/pod.py:ro \
        python:3.13-slim python3 -B /pod.py

For judgment, set -e AIDASH_DOCKER_ENABLED=false. Pass investigation-refused
to pod.py with the default capabilities, or investigation with --cap-add SYS_ADMIN
(the Execution Pod capability for the guest's private mount namespace).

`test_private_files` mounts, as the Pod may. It runs with
`--cap-add SYS_ADMIN --security-opt apparmor=unconfined -e AIDASH_TEST_MOUNTS=1`.
"""
import base64
import hashlib
import hmac
import json
import os
import signal
import sys
from pathlib import Path
import shutil
import socket
import subprocess
import time
import uuid


def verify_adopted_result(result, key):
    auth = result.get('auth')
    if not isinstance(auth, str):
        return False
    payload = {k: v for k, v in result.items() if k != 'auth'}
    canonical = json.dumps(payload, sort_keys=True, separators=(',', ':')).encode()
    expected = hmac.new(key, canonical, hashlib.sha256).hexdigest()
    return hmac.compare_digest(auth, expected)

state = Path('/scratch-system')
root = state / 'image-root/rootfs'
scratch = state / 'scratch'
proof = b'1' * 64


def invoke(*args, data=b''):
    result = subprocess.run(['/helper', *args], input=data, capture_output=True, timeout=12)
    assert not result.returncode, (args, result.stderr)
    return result


def call(*args, data=b''):
    return json.loads(invoke(*args, data=data).stdout)


def operation(code, seconds='4', kind='command', mode='normal'):
    op = str(uuid.uuid4())
    token = b'2' * 64 + b'\n' if mode == 'docker' else b''
    result = invoke('supervise', mode, kind, op, '東京🚀', '.', seconds, 'pod', code,
                    '3', 'proof-stdin', data=token + proof + b'\n')
    if kind == 'background':
        assert json.loads(result.stdout) == {'started': True}
    return op, result


def until(condition):
    for _ in range(500):
        if condition():
            return
        time.sleep(.01)
    raise AssertionError(condition)


def foreground(code, seconds='10'):
    """Start a command, and return its shell once `code` runs, without its result."""
    op = str(uuid.uuid4())
    pid = root / 'work/shell'
    pid.unlink(missing_ok=True)
    child = subprocess.Popen(['/helper', 'supervise', 'normal', 'command', op, 'run', '.', seconds, 'pod',
                              'echo $$ > shell; ' + code, '3', 'proof-stdin'],
                             stdin=subprocess.PIPE, stdout=subprocess.DEVNULL)
    child.stdin.write(proof + b'\n')
    child.stdin.close()
    until(lambda: pid.exists() and pid.read_text().endswith('\n'))
    return op, child, int(pid.read_text())


def status(pid):
    """The state letter of a process. One that is gone counts as a zombie."""
    try:
        return Path('/proc', str(pid), 'stat').read_text().rsplit(')', 1)[1].split()[0]
    except (FileNotFoundError, ProcessLookupError):
        return 'Z'


def receipt(op):
    assert call('result', str(uuid.uuid4())) is None
    for _ in range(250):
        if (state / 'operations' / (op + '.json')).exists():
            result = call('result', op)
            assert verify_adopted_result(result, proof), result
            assert result['protocol_version'] == '2.1.0'
            return result
        time.sleep(.02)
    raise AssertionError(op)


def files(op, **q):
    return call('files', op, 'pod', data=json.dumps(q).encode())


def test_files():
    assert scratch.stat().st_dev != state.stat().st_dev
    dest = scratch / 'sample'
    dest.write_bytes(b'original')
    q = dict(path='sample', run_id='run', offset=0, final=False, data='YWJjCg==')
    assert files('write', **q) == {'result': {'size': 4}}
    assert dest.read_bytes() == b'original'
    assert files('write', **dict(q, offset=4, final=True)) == {'result': {'size': 8}}
    assert dest.read_bytes() == b'abc\nabc\n'
    (scratch / 'alias').symlink_to(state)
    for path in ('alias/file', '../file', '/file', 'a//x', 'alias'):
        assert files('write', **dict(q, path=path, final=True))['error']['code'] == 'invalid_path'
    (scratch / '.gitignore').write_text('*.log\n')
    (scratch / 'ignored.log').write_text('abc')
    (scratch / 'kept.log').write_text('abc')
    read_res = files('read', path='sample', offset=2, limit=3)['result']
    assert base64.b64decode(read_res['data']) == b'c\na'
    assert files('usage')['result']['bytes'] >= len(b'c\na')
    manifest_res = files('manifest', ignore_files=['.gitignore'], include=['kept.log'], exclude=[])['result']
    manifest_paths = {entry['path'] for entry in manifest_res['files']}
    assert 'kept.log' in manifest_paths and 'ignored.log' not in manifest_paths
    search_res = files('search', path='.', glob='s*', pattern='^a(?=bc)', regex=True, max_results=1)['result']
    assert search_res['next'] == {'path': 'sample', 'line': 1}
    patch = dict(claim_id=str(uuid.uuid4()), run_id='東京', apply=True,
                 patch='*** Begin Patch\n*** Update File: sample\n@@\n-abc\n+new\n*** End Patch')
    assert files('patch', **patch, dry_run=True)['result']['changed'] == ['sample']
    assert dest.read_bytes() == b'abc\nabc\n'
    assert files('patch', **patch)['result']['changed'] == ['sample']
    assert dest.read_bytes() == b'new\nabc\n'
    assert files('patch', **dict(patch, apply=False))['result']['changed'] == ['sample']
    assert files('patch', **dict(patch, claim_id=str(uuid.uuid4()), patch=patch['patch'].replace(
        'sample', 'alias/a')))['error']['code'] == 'invalid_path'
    # Split a Japanese character across the 131076-byte search buffer boundary and verify both pages.
    jp_file = scratch / 'boundary.txt'
    jp_file.write_bytes(b'a' * 131075 + 'あ\n目標1\n目標2\n'.encode())
    first_query = dict(path='boundary.txt', pattern='目標', regex=False, max_results=1)
    first_actual = files('search', **first_query)['result']
    assert len(first_actual['matches']) == 1 and '目標1' in first_actual['matches'][0]['text']
    second_query = dict(first_query, after=first_actual['next'])
    second_actual = files('search', **second_query)['result']
    assert len(second_actual['matches']) == 1 and '目標2' in second_actual['matches'][0]['text']
    jp_file.unlink()
    # Non-ASCII patch over 2 MiB on the wire when JSON-escaped must apply cleanly.
    big_text = 'あ' * 400_000
    big_patch = dict(claim_id=str(uuid.uuid4()), run_id='東京', apply=True,
                     patch=f'*** Begin Patch\n*** Add File: big.txt\n+{big_text}\n*** End Patch')
    assert len(json.dumps(big_patch).encode()) > 2 * 1048576
    assert files('patch', **big_patch)['result'] == {'changed': ['big.txt']}
    assert (scratch / 'big.txt').read_text() == big_text + '\n'
    assert files('patch', **dict(big_patch, apply=False))['result'] == {'changed': ['big.txt']}
    (scratch / 'big.txt').unlink()
    thread = str(uuid.uuid4())
    folder = scratch / 'threads' / thread
    folder.mkdir(parents=True)
    (folder / 'link').symlink_to(dest)
    assert files('clear_thread', thread_id=thread, clears=1)['result']['cleared']
    assert not folder.exists() and dest.exists()
    # The staging mount has room, the destination mount does not.
    block = base64.b64encode(bytes(1 << 20)).decode()
    for n in range(9):
        result = files('write', **dict(q, offset=n << 20, final=n == 8, data=block))
    assert result['error']['code'] == 'scratch_disk_full'
    assert dest.read_bytes() == b'new\nabc\n'
    print('files: parity, EXDEV, ENOSPC, confinement, patch replay passed')


def test_investigation(isolated):
    """Run the supported unittest command against a disposable image."""
    work = root / 'work'
    cache = root / 'var/cache/aidash-packages'
    for folder in [work, cache, root / 'bin', root / 'etc', root / 'tmp']:
        folder.mkdir(parents=True)
    (cache / 'source').write_text('synthetic original')
    (root.parent / 'environment.json').write_text('{"PATH":"/usr/local/bin:/bin"}')
    shutil.copy('/bin/sh', root / 'bin/sh')
    if Path('/etc/ld.so.cache').exists():
        shutil.copy('/etc/ld.so.cache', root / 'etc/ld.so.cache')
    for path in ['/lib', '/lib64', '/usr/local/lib']:
        if Path(path).is_dir():
            shutil.copytree(path, root / path[1:], symlinks=True,
                            ignore=shutil.ignore_patterns('__pycache__', 'site-packages'))
    (root / 'usr/local/bin').mkdir()
    shutil.copy(sys.executable, root / 'usr/local/bin/python3')
    (work / 'test_isolated.py').write_text("""
import errno
import socket
import sys
import unittest
from pathlib import Path

class TestPod(unittest.TestCase):
    def test_synthetic(self):
        print('synthetic stdout', flush=True)
        print('synthetic stderr', file=sys.stderr, flush=True)
        cache = Path('/var/cache/aidash-packages')
        self.assertFalse((cache / 'source').exists())
        (cache / 'private').write_text('discard this')
        with self.assertRaises(PermissionError) as blocked:
            socket.socket()
        self.assertEqual(blocked.exception.errno, errno.EPERM)
        Path('ran').write_text('done')
""")
    op, result = operation('python3 -I -m unittest discover', '10', mode='investigation')
    record = receipt(op)
    assert result.stdout == result.stderr == b'', result
    assert record['status'] == 'completed' and record['active_ms'] > 0, record
    assert record['exit_code'] == (0 if isolated else 125), record
    assert (work / 'ran').exists() == isolated
    assert (cache / 'source').read_text() == 'synthetic original'
    assert not (cache / 'private').exists()
    assert not any(k in record for k in ('saved_output', 'stdout', 'stderr', 'left_running'))
    for folder in ('operations', 'operation-output'):
        for artifact in (state / folder).rglob('*'):
            if artifact.is_file():
                assert b'synthetic' not in artifact.read_bytes(), artifact
    print('investigation: isolated unittest passed' if isolated else
          'investigation: unsupported mount isolation refused before guest execution')


def test_supervise():
    (root / 'work').mkdir(parents=True)
    (root / "dev").mkdir()
    (root / "dev/null").touch()
    (root.parent / 'environment.json').write_text('{"PATH":"/bin"}')
    for path in ['/bin/sh', '/bin/sleep', '/lib', '/lib64']:
        if Path(path).is_dir():
            shutil.copytree(path, root / path[1:], symlinks=True)
        elif Path(path).exists():
            (root / 'bin').mkdir(exist_ok=True)
            shutil.copy(path, root / path[1:])
    op, out = operation(r"printf '\377\000xY'; exit 7", mode='docker')
    result = receipt(op)
    assert out.stdout == b'\xff\0xY' and result['exit_code'] == 7, (out, result)
    assert result['output_truncated']
    assert result['saved_output']['stdout'] == dict(bytes=3, sha256=hashlib.sha256(out.stdout[:3]).hexdigest())
    assert base64.b64decode(call('output', op, 'stdout', '0', '3')['data']) == out.stdout[:3]
    assert json.loads(out.stderr.split(b'\x1eaidash-result:' + b'2'*64 + b':')[1]) == result
    op, timed = operation('echo $$ > pid; sleep 30 & wait', '1')
    assert receipt(op)["status"] == "timed_out", (receipt(op), timed)
    assert not Path('/proc', (root / 'work/pid').read_text().strip()).exists()
    op, _ = operation('sleep 30', '10', 'background')
    marker = call('running', op)['supervisor']
    assert verify_adopted_result(marker, proof)
    invoke('stop', op, 'pod')
    assert receipt(op)['status'] == 'stopped'
    # A stop of the command alone ends the command, also before it starts.
    for kind in ('command', 'background'):
        op = str(uuid.uuid4())
        early = subprocess.run(['/helper', 'stop-command', op, 'pod'], capture_output=True, timeout=12)
        assert early.returncode, early
        invoke('supervise', 'normal', kind, op, 'run', '.', '10', 'pod', ': > started',
               '3', 'proof-stdin', data=proof + b'\n')
        assert receipt(op)['status'] == 'stopped' and not (root / 'work/started').exists()
    op, _ = operation('sleep 30', '10', 'background')
    invoke('stop-command', op, 'pod')
    assert receipt(op)['status'] == 'stopped'
    op, child, _ = foreground('sleep 30 & sleep 30')
    with child:
        invoke('stop-command', op, 'pod')
        assert receipt(op)['status'] == 'stopped' and child.wait(timeout=5) == 0
    # It spares what the command left running, and so does the time limit. Both
    # are due here before the supervisor has seen that the command ended.
    for seconds in ('10', '4'):
        (root / 'work/go').unlink(missing_ok=True)
        op, child, shell = foreground('sleep 30 & while [ ! -e go ]; do sleep .05; done; exit 4', seconds)
        with child:
            supervisor = call('running', op)['supervisor']['pid']
            os.kill(supervisor, signal.SIGSTOP)
            try:
                until(lambda pid=supervisor: status(pid) == 'T')
                (root / 'work/go').touch()
                until(lambda pid=shell: status(pid) == 'Z')
                if seconds == '4':
                    time.sleep(4)
                else:
                    invoke('stop-command', op, 'pod')
                    # Longer than the 100 ms between two looks for the marker.
                    time.sleep(.3)
            finally:
                os.kill(supervisor, signal.SIGCONT)
            result = receipt(op)
            assert (result['status'], result['exit_code']) == ('completed', 4), result
            assert child.wait(timeout=5) == 0
        # The supervisor looks for the marker every 100 ms.
        invoke('stop-command', op, 'pod')
        time.sleep(1)
        left = result['left_running']
        assert call('running', left)['running']
        invoke('stop', left, 'pod')
        assert receipt(left)['status'] == 'stopped'
    op, _ = operation('sleep 3 & exit 4')
    assert receipt(op)['left_running'] == op + '.left'
    assert receipt(op + '.left')['status'] == 'completed'
    op, _ = operation("echo 'sh: cannot fork' >&2; exit 1", 'background', 'background')
    assert receipt(op)['error_code'] == 'pod_process_limit'
    poll = {op: dict(claim=False, offsets=dict(stdout=0, stderr=0))}
    row = call('results', 'pod', '32', data=json.dumps(poll).encode())[op]
    assert row['result'] == receipt(op) and row['output']['stderr']['data'] == 'c2g6'
    invoke('forget', op, 'pod')
    assert call('claim', op, 'pod', 'recover')['created']
    print('supervise: guest-exec, proof, binary output, timeout, stop, adoption, diagnostics passed')


def test_private_files():
    """Such a command neither sees the files of others nor leaves any."""
    if 'AIDASH_TEST_MOUNTS' not in os.environ:
        print('private files: skipped, needs the rights to mount')
        return
    empty = ['/work', '/scratch', '/tmp', '/dev/shm', '/var/cache/aidash-packages']

    def said(op, stream):
        return base64.b64decode(call('output', op, stream, '0', '4096')['data']).decode()

    for folder in empty:
        (root / folder[1:]).mkdir(parents=True, exist_ok=True)
        (root / folder[1:] / 'secret').write_text('of another Task')
    (root / 'proc').mkdir(exist_ok=True)
    subprocess.run(['mount', '-t', 'proc', 'proc', root / 'proc'], check=True)
    for name in ('cat', 'umount'):
        shutil.copy(shutil.which(name), root / 'bin' / name)
    before = {p for p in root.rglob('*') if root / 'proc' not in p.parents}
    for kind in ('command', 'background'):
        stage = Path('/tmp/aidash-script-' + str(uuid.uuid4()))
        stage.mkdir()
        (stage / 'input').write_text('mine')
        code = '; '.join(
            [f'[ -e {f}/secret ] && exit 9; echo left > {f}/left || exit 8' for f in empty]
            + [f'(echo left > {f}/left) 2>/dev/null && exit 7' for f in ('', '/bin', '/dev', '/var')]
            + ['umount /work 2>/dev/null && exit 6',
               'while read -r key value; do [ "$key" = CapEff: ] && echo "$value"; done < /proc/self/status',
               f'cat {stage}/input; echo result > {stage}/output'])
        op = str(uuid.uuid4())
        invoke('supervise', 'normal', kind, op, 'run', '.', '10', 'pod', code,
               '4096', 'proof-stdin', 'private-files', stage, data=proof + b'\n')
        result = receipt(op)
        assert result['exit_code'] == 0, (result, said(op, 'stderr'))
        rights, mine = said(op, 'stdout').split()
        assert mine == 'mine' and not int(rights, 16) >> 21 & 1, rights
        assert (stage / 'output').read_text() == 'result\n'
        assert {p for p in root.rglob('*') if root / 'proc' not in p.parents} == before
    # A Docker Pod gives such a command normal rights too.
    op = str(uuid.uuid4())
    invoke('supervise', 'docker', 'command', op, 'run', '.', '10', 'pod', 'umount /work',
           '4096', 'proof-stdin', 'private-files', stage, data=b'2' * 64 + b'\n' + proof + b'\n')
    assert receipt(op)['exit_code'], receipt(op)
    print('private files: nothing seen, nothing left, no rights to undo it passed')


def test_probe():
    invoke('probe', 'image-volume', '/helper')
    with socket.socket() as server, socket.socket() as closed:
        server.bind(('127.0.0.1', 0))
        server.listen()
        closed.bind(('127.0.0.1', 0))
        targets = {k: dict(address='127.0.0.1', port=closed.getsockname()[1])
                   for k in ('metadata', 'peer', 'internet', 'node')}
        targets['gateway'] = dict(address='127.0.0.1', port=server.getsockname()[1])
        result = call('probe', 'normal', str(root), 'network', json.dumps(targets))
        assert result == dict(gateway=True, metadata=False, peer=False, internet=False,
                              node=False, raw_sent=False)
    print('probe: read-only volume and guest loopback controls passed')


def test_browser():
    helpers = Path('/.aidash-helpers')
    helpers.mkdir()
    (helpers / 'aidash-pod-helper').symlink_to('/helper')
    (helpers / 'manifest.json').write_bytes(invoke('manifest').stdout)
    Path('/run/aidash').mkdir()
    path = '/run/aidash/mcp-browser-test.sock'
    script = """
import json, sys
for line in sys.stdin:
    m = json.loads(line)
    if 'id' in m:
        print(json.dumps(dict(id=m['id'], result={'content': [
            {'type':'text','text':m.get('params', {}).get('name','init')}]})), flush=True)
"""
    config = dict(command=[sys.executable, '-c', script], install='', env={}, plugin_data='.')
    with subprocess.Popen([helpers / 'aidash-pod-helper', 'mcp', 'serve', path, json.dumps(config)],
                          cwd=scratch) as bridge:
        try:
            for _ in range(200):
                if Path(path).exists():
                    break
                time.sleep(.02)
            answer = subprocess.run(['/sandbox-tools', 'browser', 'ctl', 'call', 'test', '3'],
                                    input=b'{"tool":"browser_snapshot"}', check=True,
                                    capture_output=True, timeout=8)
            assert json.loads(answer.stdout) == dict(is_error=False, content=[
                dict(type='text', text='browser_snapshot')])
        finally:
            bridge.terminate()
            assert bridge.wait(timeout=7) == 0
    assert not Path(path).exists()
    print('browser: sandbox tool call through the mounted bridge passed')


if __name__ == '__main__':
    assert call('manifest')['protocol_version'].startswith('2.')
    if sys.argv[1:] in (['investigation'], ['investigation-refused']):
        test_investigation(sys.argv[1] == 'investigation')
        sys.exit(0)
    test_files()
    test_supervise()
    test_private_files()
    test_probe()
    test_browser()
