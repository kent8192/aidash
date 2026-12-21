"""Exercise stdin, host commands, filesystem and Python Runner as separate processes."""
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import unittest
import uuid

sys.path.insert(0, str(Path(__file__).resolve().parents[3]))
from control import Runner
import base_transfer

BINARY = os.environ['AIDASH_NODE_GUARD_BINARY']


class GuardCLI(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        root = self.root = Path(tmp.name).resolve()
        self.area, self.pod = str(uuid.uuid4()), str(uuid.uuid4())
        self.cid = 'a' * 64
        self.record = dict(area_id=self.area, pod_uid=self.pod, container_id=self.cid,
                           image='image', epoch=1)
        self.state = root / 'state' / (self.area + '.json')
        self.status = root / 'status'
        self.status.write_text('running')
        self.volumes = root / self.pod / 'volumes/kubernetes.io~empty-dir'
        (self.volumes / 'work').mkdir(parents=True)
        info = {'ID': self.cid, 'Runtime': {'Name': 'io.containerd.runsc.v1'},
                'Labels': {'io.kubernetes.pod.uid': self.pod,
                           'io.kubernetes.pod.namespace': 'aidash-sandbox',
                           'io.kubernetes.pod.name': 'operation-test',
                           'io.kubernetes.container.name': 'execution'}}
        (root / 'ctr').write_text("""#!/bin/sh
test "$*" = "-n k8s.io containers info $CID" || exit 2
echo '""" + json.dumps(info) + """'
""")
        (root / 'runsc').write_text('''#!/bin/sh
cd "$AIDASH_RUNSC_ROOT" || exit 2
test "$1" = "--root=$PWD" || exit 2
case "$2" in
state) printf '{"id":"%s","pid":%s,"status":"%s","annotations":{"io.kubernetes.cri.image-name":"image"}}' "$3" "${TEST_PID:-0}" "$(cat status)" ;;
pause) echo paused > status ;;
resume) echo running > status ;;
list) test "$3" = --quiet && echo "$CID" ;;
delete) test "$3" = --force && test "$4" = "$CID" && touch deleted ;;
*) exit 2 ;;
esac
''')
        for name in ('ctr', 'runsc'):
            (root / name).chmod(0o755)
        os.environ.update(AIDASH_GUARD_STATE=str(self.state.parent), CID=self.cid,
                          AIDASH_GUARD_LEGACY_STATE=str(root / 'old'),
                          AIDASH_KUBELET_PODS=str(root), AIDASH_RUNSC_ROOT=str(root),
                          AIDASH_CTR_BINARY=str(root / 'ctr'), AIDASH_RUNSC_BINARY=str(root / 'runsc'))
        self.runner = object.__new__(Runner)
        self.runner.config = {'node_guard': ['must-use-native']}

    def call(self, action, **kwargs):
        return self.runner.guard(self.record, action, **kwargs)

    def test_lifecycle(self):
        self.assertEqual(self.call('validate')['status'], 'running')
        with self.assertRaisesRegex(RuntimeError, 'termination_unconfirmed'):
            self.call('terminate')
        self.assertFalse(self.state.exists())
        self.assertTrue(self.call('pause')['writer_frozen'])
        self.assertEqual(self.state.stat().st_mode & 0o777, 0o600)
        self.assertEqual(self.call('resume')['status'], 'running')
        self.assertTrue(self.call('freeze')['writer_frozen'])
        self.assertFalse(list(self.state.parent.glob('*.pending')))
        work = self.volumes / 'work'
        (work / 'file').write_bytes(b'abc')
        self.assertEqual(self.call('read', path='file', offset=1), {'data': 'YmM='})
        (work / 'link').symlink_to(work)
        for path in ('link/file', '../file', '/file'):
            with self.assertRaises(RuntimeError):
                self.call('read', path=path, offset=0)
        self.status.write_text('stopped')
        self.assertTrue(self.call('delete')['termination_confirmed'])
        self.assertTrue((self.root / 'deleted').exists())
        (self.root / 'ctr').unlink()
        self.assertTrue(self.call('status')['termination_confirmed'])
        with self.assertRaises(RuntimeError):
            self.call('resume')

    def test_binding(self):
        for key, bad in [('image', 'other'), ('container_id', '-'+self.cid), ('pod_uid', '../'),
                         ('area_id', 'x'), ('epoch', True), ('image', 'image; false')]:
            with self.assertRaises(RuntimeError):
                self.runner.guard(dict(self.record, **{key: bad}), 'validate')

    def test_stream_from_runner(self):
        blob = b'payload' * 200000
        checksum = hashlib.sha256(blob).hexdigest()
        manifest = json.dumps({'dir/item': checksum}).encode()
        version = hashlib.sha256(manifest).hexdigest()
        (self.root / checksum).write_bytes(blob)
        (self.root / version).write_bytes(manifest)
        cache = self.root / 'cache'
        self.runner.environment = dict(os.environ, AIDASH_NODE_CACHE=str(cache),
                                       AIDASH_NODE_CACHE_BYTES=str(32 << 20))
        args, native = base_transfer.guard_command([], ['legacy'], 'node-cache',
                                                   self.runner.environment)
        self.assertTrue(native)
        for _ in range(2):
            base_transfer.send_version(self.runner, args, dict(space=self.area, version=version),
                                       self.root)
            self.assertEqual((cache / 'spaces' / self.area / version / 'work/dir/item').read_bytes(), blob)

    def test_result_budget(self):
        op = str(uuid.uuid4())
        cells = self.volumes / 'control-temp/cells'
        cells.mkdir(parents=True)
        result = cells / (op + '.result')
        result.write_text('{"status":"completed"}')
        self.assertEqual(self.call('cell_status', operation_id=op), {'status': 'completed'})
        with result.open('ab') as f:
            f.truncate((24 << 20) + 1)
        with self.assertRaisesRegex(RuntimeError, 'result budget'):
            self.call('cell_status', operation_id=op)

    @unittest.skipUnless(sys.platform == 'linux', 'requires Linux pidfds')
    def test_real_pidfd_deadline(self):
        with subprocess.Popen(['/bin/sleep', '30']) as process:
            os.environ.update(TEST_PID=str(process.pid),
                              AIDASH_SENTRY_BINARIES=json.dumps(['/bin/sleep']))
            try:
                self.call('freeze', idle_seconds=0)
                with subprocess.Popen([BINARY, 'watch']) as watcher:
                    try:
                        self.assertEqual(process.wait(timeout=5), -9)
                        self.assertTrue(self.call('status')['termination_confirmed'])
                    finally:
                        watcher.kill()
            finally:
                os.environ.pop('TEST_PID')
                os.environ.pop('AIDASH_SENTRY_BINARIES')
                process.kill()

    @unittest.skipUnless(sys.platform == 'linux', 'requires procfs')
    def test_helper_receipt_requires_durable_verified_limit(self):
        helpers = self.volumes / 'helpers'
        helpers.mkdir()
        pod_name = 'scratch-' + self.area.replace('-', '') + '0' * 16
        ctr = self.root / 'ctr'
        ctr.write_text(ctr.read_text().replace('operation-test', pod_name).replace('execution', 'helpers'))
        fields = dict(protocol='aidash-runner/2', pod_name=pod_name, container_name='helpers')
        process = self.enterContext(subprocess.Popen(['/bin/sleep', '30']))
        self.addCleanup(process.kill)
        pid = process.pid
        start = Path(f'/proc/{pid}/stat').read_text().rsplit(')', 1)[1].split()[19]
        self.state.parent.mkdir()
        self.state.write_text(json.dumps(dict(self.record, **fields, action='v2_limits',
                                              sentry_pid=pid, sentry_start=start, guest_processes=128)))
        os.environ['TEST_PID'] = str(pid)
        try:
            with self.assertRaisesRegex(RuntimeError, 'guest limit mismatch'):
                self.call('v2_ready', **fields, guest_processes=129)
            self.assertFalse((helpers / '.guard-ready').exists())
            self.assertTrue(self.call('v2_ready', **fields, guest_processes=128)['ready'])
            self.assertEqual((helpers / '.guard-ready').read_text(), '128')
        finally:
            os.environ.pop('TEST_PID')

    def test_watch(self):
        old = self.root / 'old' / self.state.name
        old.parent.mkdir()
        old.write_text(json.dumps(dict(self.record, terminated=True, frozen=True)))
        self.status.write_text('stopped')
        with subprocess.Popen([BINARY, 'watch']) as watcher:
            try:
                for _ in range(100):
                    if (self.root / 'deleted').exists():
                        break
                    time.sleep(.05)
                self.assertTrue((self.root / 'deleted').exists())
                self.assertTrue(old.exists())
                self.assertFalse(json.loads(self.state.read_bytes())['frozen'])
                self.assertTrue(self.call('status')['termination_confirmed'])
                subprocess.run([BINARY, 'ready'], check=True)
            finally:
                watcher.kill()


if __name__ == '__main__':
    unittest.main()
