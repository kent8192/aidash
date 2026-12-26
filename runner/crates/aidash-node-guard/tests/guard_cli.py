"""Exercise stdin, host commands, filesystem as separate processes."""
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
delete) test "$3" = --force && test "$4" = "$CID" && test ! -f fail-delete && touch deleted ;;
*) exit 2 ;;
esac
''')
        for name in ('ctr', 'runsc'):
            (root / name).chmod(0o755)
        self.env_patch = dict(
            AIDASH_GUARD_STATE=str(self.state.parent),
            AIDASH_SANDBOX_NAMESPACE='aidash-sandbox',
            CID=self.cid,
            AIDASH_KUBELET_PODS=str(root),
            AIDASH_RUNSC_ROOT=str(root),
            AIDASH_CTR_BINARY=str(root / 'ctr'),
            AIDASH_RUNSC_BINARY=str(root / 'runsc'),
        )
        old_env = os.environ.copy()
        self.addCleanup(lambda: (os.environ.clear(), os.environ.update(old_env)))
        os.environ.pop('AIDASH_GUARD_LEGACY_STATE', None)
        os.environ.pop('AIDASH_GUARD_TOMBSTONE_RETENTION_SECONDS', None)
        os.environ.update(self.env_patch)

    def call(self, action, **kwargs):
        request = dict(self.record, action=action)
        request.update(kwargs)
        result = subprocess.run([BINARY], input=json.dumps(request).encode(),
                                capture_output=True, timeout=45)
        value = json.loads(result.stdout)
        if result.returncode:
            raise RuntimeError(value['error'])
        return value

    def test_stage_only_allows_bound_termination(self):
        ctr = self.root / 'ctr'
        ctr.write_text(ctr.read_text().replace('operation-test', 'operation-' + self.area)
                       .replace('execution', 'stage'))
        self.status.write_text('stopped')
        with self.assertRaises(RuntimeError):
            self.call('validate', container_name='stage')
        with self.assertRaises(RuntimeError):
            self.call('validate', container_name='stage', terminated=True)
        with self.assertRaises(RuntimeError):
            self.call('terminate')
        # Transient runsc delete failure queues stage cleanup and watchdog drains it cleanly.
        (self.root / 'fail-delete').write_text('1')
        self.assertTrue(self.call('terminate', container_name='stage')['termination_confirmed'])
        self.assertFalse((self.root / 'deleted').exists())
        queued = self.state.parent / 'runtime-cleanup' / f'{self.cid}.json'
        self.assertTrue(queued.exists())
        queued_row = json.loads(queued.read_text())
        self.assertEqual(queued_row.get('action'), 'terminate')
        self.assertEqual(queued_row.get('container_name'), 'stage')

        (self.root / 'fail-delete').unlink()
        with subprocess.Popen([BINARY, 'watch']) as watcher:
            try:
                for _ in range(100):
                    if (self.root / 'deleted').exists() and not queued.exists():
                        break
                    time.sleep(.05)
                self.assertTrue((self.root / 'deleted').exists())
                self.assertFalse(queued.exists())
            finally:
                watcher.kill()
                watcher.wait()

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
        self.assertFalse((self.state.parent / 'runtime-cleanup' / f'{self.cid}.json').exists())
        (self.root / 'ctr').unlink()
        self.assertTrue(self.call('status')['termination_confirmed'])
        with self.assertRaises(RuntimeError):
            self.call('resume')

    def test_binding(self):
        for key, bad in [('image', 'other'), ('container_id', '-' + self.cid), ('pod_uid', '../'),
                         ('area_id', 'x'), ('epoch', True), ('image', 'image; false')]:
            with self.assertRaises(RuntimeError):
                self.call('validate', **{key: bad})

    def test_stream_from_runner(self):
        blob = b'payload' * 200000
        checksum = hashlib.sha256(blob).hexdigest()
        manifest = json.dumps({'dir/item': checksum}).encode()
        version = hashlib.sha256(manifest).hexdigest()
        cache = self.root / 'cache'
        env = dict(os.environ, AIDASH_NODE_CACHE=str(cache), AIDASH_NODE_CACHE_BYTES=str(32 << 20))
        header = dict(space=self.area, version=version, manifest_bytes=len(manifest))
        frame = json.dumps(header).encode() + b'\n' + manifest + len(blob).to_bytes(8, 'big') + blob
        for _ in range(2):
            subprocess.run([BINARY, 'node-cache', 'space'], env=env, input=frame, check=True)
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

    def test_terminate_inline_delete_and_async_fallback(self):
        # Case A: stopped container is deleted inline during terminate with no leftover queue file.
        self.status.write_text('stopped')
        self.assertTrue(self.call('terminate')['termination_confirmed'])
        self.assertTrue((self.root / 'deleted').exists())
        self.assertFalse((self.state.parent / 'runtime-cleanup' / f'{self.cid}.json').exists())
        tombstone = json.loads(self.state.read_bytes())
        self.assertIsInstance(tombstone.get('terminated_at'), (int, float))

        # Case B: transient runsc delete failure still returns termination_confirmed and retries via watch.
        (self.root / 'deleted').unlink()
        (self.root / 'fail-delete').write_text('1')
        area2, pod2 = str(uuid.uuid4()), str(uuid.uuid4())
        cid2 = 'b' * 64
        self.cid = cid2
        self.record = dict(area_id=area2, pod_uid=pod2, container_id=cid2, image='image', epoch=1)
        os.environ['CID'] = cid2
        info = {'ID': cid2, 'Runtime': {'Name': 'io.containerd.runsc.v1'},
                'Labels': {'io.kubernetes.pod.uid': pod2,
                           'io.kubernetes.pod.namespace': 'aidash-sandbox',
                           'io.kubernetes.pod.name': 'operation-test',
                           'io.kubernetes.container.name': 'execution'}}
        (self.root / 'ctr').write_text(f"""#!/bin/sh
test "$*" = "-n k8s.io containers info $CID" || exit 2
echo '{json.dumps(info)}'
""")
        (self.root / 'ctr').chmod(0o755)
        self.assertTrue(self.call('terminate')['termination_confirmed'])
        self.assertFalse((self.root / 'deleted').exists())
        queued = self.state.parent / 'runtime-cleanup' / f'{cid2}.json'
        self.assertTrue(queued.exists())

        (self.root / 'fail-delete').unlink()
        with subprocess.Popen([BINARY, 'watch']) as watcher:
            try:
                for _ in range(100):
                    if (self.root / 'deleted').exists() and not queued.exists():
                        break
                    time.sleep(.05)
                self.assertTrue((self.root / 'deleted').exists())
                self.assertFalse(queued.exists())
                subprocess.run([BINARY, 'ready'], check=True)
            finally:
                watcher.kill()
                watcher.wait()

    def test_watch_ignores_legacy_env_and_drains_owned_cleanup(self):
        legacy = self.root / 'old'
        legacy.mkdir()
        foreign_area = str(uuid.uuid4())
        (legacy / f'{foreign_area}.json').write_text(json.dumps(dict(
            area_id=foreign_area, pod_uid=str(uuid.uuid4()), container_id='f' * 64,
            image='image', epoch=1, terminated=True,
            native_cleanup_root=str(self.root),
            native_cleanup_namespace='foreign-sandbox',
        )))
        os.environ['AIDASH_GUARD_LEGACY_STATE'] = str(legacy)
        self.state.parent.mkdir(parents=True, exist_ok=True)
        self.state.write_text(json.dumps(dict(
            self.record, terminated=True, frozen=False,
            native_cleanup_root=str(self.root),
            native_cleanup_namespace='aidash-sandbox',
        )))
        self.status.write_text('stopped')
        with subprocess.Popen([BINARY, 'watch']) as watcher:
            try:
                for _ in range(100):
                    if (self.root / 'deleted').exists():
                        break
                    time.sleep(.05)
                self.assertTrue((self.root / 'deleted').exists())
                self.assertFalse((self.state.parent / f'{foreign_area}.json').exists())
                self.assertTrue(self.call('status')['termination_confirmed'])
                subprocess.run([BINARY, 'ready'], check=True)
            finally:
                watcher.kill()
                watcher.wait()

    def test_watch_foreign_and_corrupt_entries_do_not_starve_owned_cleanup(self):
        queue = self.state.parent / 'runtime-cleanup'
        queue.mkdir(parents=True)
        # Seed 150 foreign-namespace records whose names sort BEFORE self.cid ('a'*64)
        # so a naive 1/200ms round-robin would take >30s and starve the owned entry.
        for i in range(150):
            fcid = f'{i:064x}'
            (queue / f'{fcid}.json').write_text(json.dumps(dict(
                area_id=str(uuid.uuid4()), pod_uid=str(uuid.uuid4()),
                container_id=fcid, image='image', epoch=1, terminated=True,
                native_cleanup_root=str(self.root),
                native_cleanup_namespace='other-sandbox',
            )))
        # Seed corrupt JSON and mismatched-filename entries that must be quarantined.
        (queue / ('0' * 63 + 'z' + '.json')).write_text('{not valid json')
        (queue / ('1' * 64 + '.json')).write_text(json.dumps(dict(
            area_id=str(uuid.uuid4()), pod_uid=str(uuid.uuid4()),
            container_id='2' * 64, image='image', epoch=1, terminated=True,
            native_cleanup_root=str(self.root),
            native_cleanup_namespace='aidash-sandbox',
        )))
        (queue / ('3' * 64 + '.json')).write_text(json.dumps(dict(
            area_id=str(uuid.uuid4()), pod_uid=str(uuid.uuid4()),
            container_id='3' * 64, image='image', epoch=1, terminated=True,
        )))
        # Seed the single valid owned cleanup entry.
        (queue / f'{self.cid}.json').write_text(json.dumps(dict(
            self.record, terminated=True,
            native_cleanup_root=str(self.root),
            native_cleanup_namespace='aidash-sandbox',
        )))
        self.status.write_text('stopped')
        started = time.monotonic()
        with subprocess.Popen([BINARY, 'watch'], stderr=subprocess.PIPE) as watcher:
            try:
                for _ in range(200):
                    if (self.root / 'deleted').exists() and not list(queue.glob('*.json')):
                        break
                    time.sleep(.05)
                elapsed = time.monotonic() - started
                self.assertTrue((self.root / 'deleted').exists())
                self.assertEqual(list(queue.glob('*.json')), [])
                self.assertLess(elapsed, 10.0, f'cleanup starved: {elapsed:.2f}s')
                quarantine = self.state.parent / 'runtime-cleanup-quarantine'
                quarantined = sorted(p.name for p in quarantine.glob('*.json'))
                self.assertEqual(len(quarantined), 3)
            finally:
                watcher.kill()
                watcher.wait()

    def test_watch_foreign_and_unowned_tombstones_never_enqueue_cleanup(self):
        self.state.parent.mkdir(parents=True)
        foreign_area = str(uuid.uuid4())
        legacy_area = str(uuid.uuid4())
        (self.state.parent / f'{foreign_area}.json').write_text(json.dumps(dict(
            area_id=foreign_area, pod_uid=str(uuid.uuid4()), container_id='d' * 64,
            image='image', epoch=1, terminated=True,
            native_cleanup_root=str(self.root),
            native_cleanup_namespace='other-sandbox',
        )))
        (self.state.parent / f'{legacy_area}.json').write_text(json.dumps(dict(
            area_id=legacy_area, pod_uid=str(uuid.uuid4()), container_id='e' * 64,
            image='image', epoch=1, terminated=True,
        )))
        with subprocess.Popen([BINARY, 'watch'], stderr=subprocess.PIPE) as watcher:
            try:
                time.sleep(0.8)
                queue = self.state.parent / 'runtime-cleanup'
                self.assertEqual(list(queue.glob('*.json')) if queue.exists() else [], [])
                subprocess.run([BINARY, 'ready'], check=True)
            finally:
                watcher.kill()
                _, stderr = watcher.communicate(timeout=5)
                self.assertEqual(stderr, b'')

    def test_watch_gc_keeps_an_expired_tombstone_whose_cleanup_was_never_queued(self):
        queue = self.state.parent / 'runtime-cleanup'
        queue.mkdir(parents=True)
        # The guard opens no symlink, so every handoff fails, and a dangling one
        # does not count as a queued entry.
        (queue / f'{self.cid}.json').symlink_to(self.root / 'absent')
        self.state.write_text(json.dumps(dict(
            self.record, terminated=True, terminated_at=time.time() - 3600,
            native_cleanup_root=str(self.root), native_cleanup_namespace='aidash-sandbox',
        )))
        swept = self.state.parent / f'{uuid.uuid4()}.json'
        swept.write_text(json.dumps(dict(
            self.record, area_id=swept.stem, container_id='d' * 64, terminated=True,
            terminated_at=time.time() - 3600, native_cleanup_root=str(self.root),
            native_cleanup_namespace='other-sandbox',
        )))
        os.environ['AIDASH_GUARD_TOMBSTONE_RETENTION_SECONDS'] = '60'
        with subprocess.Popen([BINARY, 'watch'], stderr=subprocess.DEVNULL) as watcher:
            try:
                for _ in range(100):
                    if not swept.exists():
                        break
                    time.sleep(.05)
                self.assertFalse(swept.exists())
                self.assertTrue(self.state.exists())
            finally:
                watcher.kill()
                watcher.wait()

    def test_watch_gc_prunes_expired_tombstones_and_bounds_quarantine(self):
        self.state.parent.mkdir(parents=True)
        queue = self.state.parent / 'runtime-cleanup'
        queue.mkdir()
        quarantine = self.state.parent / 'runtime-cleanup-quarantine'
        quarantine.mkdir()
        old_ts = time.time() - 3600
        fresh_ts = time.time() + 3600

        expired_area = str(uuid.uuid4())
        fresh_area = str(uuid.uuid4())
        pending_area = self.area
        pending_cid = self.cid
        (self.state.parent / f'{expired_area}.json').write_text(json.dumps(dict(
            area_id=expired_area, pod_uid=str(uuid.uuid4()), container_id='d' * 64,
            image='image', epoch=1, terminated=True, terminated_at=old_ts,
            native_cleanup_queued=True, native_cleanup_owner=str(self.state.parent),
            native_cleanup_root=str(self.root), native_cleanup_namespace='aidash-sandbox',
        )))
        (self.state.parent / f'{fresh_area}.json').write_text(json.dumps(dict(
            area_id=fresh_area, pod_uid=str(uuid.uuid4()), container_id='e' * 64,
            image='image', epoch=1, terminated=True, terminated_at=fresh_ts,
            native_cleanup_queued=True, native_cleanup_owner=str(self.state.parent),
            native_cleanup_root=str(self.root), native_cleanup_namespace='aidash-sandbox',
        )))
        (self.state.parent / f'{pending_area}.json').write_text(json.dumps(dict(
            area_id=pending_area, pod_uid=self.pod, container_id=pending_cid,
            image='image', epoch=1, terminated=True, terminated_at=old_ts,
            native_cleanup_queued=True, native_cleanup_owner=str(self.state.parent),
            native_cleanup_root=str(self.root), native_cleanup_namespace='aidash-sandbox',
        )))
        # Keep pending_cid failing transiently so it remains queued during the GC sweep.
        self.status.write_text('stopped')
        (self.root / 'fail-delete').write_text('1')
        (queue / f'{pending_cid}.json').write_text(json.dumps(dict(
            area_id=pending_area, pod_uid=self.pod, container_id=pending_cid,
            image='image', epoch=1, terminated=True,
            native_cleanup_root=str(self.root), native_cleanup_namespace='aidash-sandbox',
        )))
        # Seed 110 fresh quarantine files + 2 expired quarantine files.
        for i in range(110):
            p = quarantine / f'fresh-{i:03d}.json'
            p.write_text('{}')
            os.utime(p, (fresh_ts + i, fresh_ts + i))
        for i in range(2):
            p = quarantine / f'expired-{i}.json'
            p.write_text('{}')
            os.utime(p, (old_ts, old_ts))

        os.environ['AIDASH_GUARD_TOMBSTONE_RETENTION_SECONDS'] = '60'
        with subprocess.Popen([BINARY, 'watch']) as watcher:
            try:
                for _ in range(100):
                    if not (self.state.parent / f'{expired_area}.json').exists():
                        break
                    time.sleep(.05)
                self.assertFalse((self.state.parent / f'{expired_area}.json').exists())
                self.assertTrue((self.state.parent / f'{fresh_area}.json').exists())
                self.assertTrue((self.state.parent / f'{pending_area}.json').exists())
                remaining_q = sorted(p.name for p in quarantine.glob('*.json'))
                self.assertEqual(len(remaining_q), 100)
                self.assertNotIn('expired-0.json', remaining_q)
                self.assertNotIn('fresh-000.json', remaining_q)
                self.assertIn('fresh-109.json', remaining_q)
            finally:
                watcher.kill()
                watcher.wait()


if __name__ == '__main__':
    unittest.main()
